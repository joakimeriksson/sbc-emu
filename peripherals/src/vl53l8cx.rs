//! ST's VL53L8CX, an 8×8 multizone time-of-flight ranging sensor, as ST's ultra-lite driver (the
//! ULD, `vl53l8cx_api.c` 1.2.1, firmware MM1.7) drives it: Pollen's `tofd` on the Microduck,
//! over a spidev, polled. The sensor's MCU runs firmware the host uploads at every start, and
//! that firmware is binary-only, so the chip side is inferred from what the ULD writes, polls
//! and parses. What is modelled, in the order the host meets it:
//!
//! - **the bus**: a transaction is a chip-select-active period; its first two bytes are a
//!   big-endian 15-bit index with bit 15 set for a write, the data follows and the index
//!   advances byte by byte. The same registers answer on I²C (the 16-bit index, then data;
//!   reads go on from the index), for a board that wires the sensor there.
//! - **pages**: index 0x7FFF selects the page, in every page. Page 0 holds the ID (device 0xF0,
//!   revision 0x0C: what both the ULD's `is_alive` and `tofd`'s probe ask) and the boot
//!   controls; page 1 the firmware-access handshake (0x0021 reads 4 once 0x0006 bit 0 is set);
//!   pages 9, 10 and 11 the firmware RAM (0x8000 + 0x8000 + 0x5000 bytes); page 2 the host
//!   interface: the ranging results from 0, the command area at 0x2C00-0x2FFF. Every other
//!   register keeps what is written. The sensor comes up in page 2, where the ULD leaves it.
//! - **boot**: the soft reset (0x000A bit 1), after which GO2 status 0x0006 reads 1 (ready); the
//!   firmware download; the MCU held (0x000B = 0) and booted from RAM (0x000B = 1). Booted
//!   firmware clears its memory and leaves its checksum at 0x2FFC. The model knows a firmware by
//!   the CRC-32 of the RAM it boots from: the image this ULD ships (two of whose bytes fall on
//!   index 0x7FFF and so land in the page register, on the chip too) gets ST's checksum,
//!   0x28C6ADAC; any other image gets its own CRC-32, so the ULD's checksum test fails, and
//!   that firmware answers no command (the ULD then times out). A new ULD's firmware needs its
//!   pair added to `FIRMWARES`.
//! - **commands** (ST's "DCI"): a packet that ends at 0x2FFF, whose last word is `id, kind,
//!   length` and whose length says where it starts. Kind 1 writes a list of blocks into the
//!   firmware's 64 KiB of data memory, kind 2 reads blocks back to 0x2C04, kind 3 starts
//!   ranging. A block is a big-endian header (index 16 bits, size 12, type 4: type 1-12 means
//!   `size` elements of `type` bytes) and its data, in big-endian 32-bit words; a header of type
//!   15 ends the list. A command finishes at once, as status `id, 3, 0, 0` at 0x2C00 (`id, 3,
//!   0x7F, 0` for a packet that does not parse: the ULD reads it as an MCU error). So a
//!   configuration reads back what was written, and the ULD's read-modify-writes (resolution,
//!   frequency, ranging mode, ...) work on the default configuration it uploaded. The NVM read
//!   returns calibration of zeros.
//! - **ranging**: at start, the frame layout from the output list and enables the host wrote,
//!   sized as the ULD sizes it (it reads the size back at 0x5448 and refuses to range if it
//!   differs), and a period of 1/frequency s of virtual time, the frequency (DCI 0x5458)
//!   clamped to 1-15 Hz at 8×8, 1-60 Hz at 4×4. Each period a frame appears at page 2 index 0:
//!   a status word (stream count 0-254, then 0x05, 0x05, 0x10: what `check_data_ready` waits
//!   for), a header word with the frame number, every enabled block (copied from where the
//!   firmware keeps its results), and a footer repeating the frame number (the ULD's
//!   corrupted-frame test). A frame changes only between bus transactions, so a read never sees
//!   two frames. The laser-safety word reads clear.
//! - **the scene**: distances come from a [`DepthFeed`], millimetres per zone, row-major as the
//!   ULD numbers zones; with no feed, or nothing in it, a wall at 1200 mm. A zone at 0 or beyond
//!   4 m has no target: status 255, distance 0. Any other is a valid target (status 5) with a
//!   plausible ambient rate, a signal falling with the square of the distance, sigma growing
//!   with it, 50 % reflectance, one target detected. At 4×4 a zone is the mean of its four 8×8
//!   zones' targets.
//! - **stop**: the host's MCU stop (0x0015 = 0x16, then 0x0014 = 1) stops ranging; GO2 status
//!   reads 0x81 / 0x84 until 0x0014 is cleared.
//!
//! Not modelled: the interrupt pin (`tofd` polls: `irq` stays false), sleep beyond the GO2
//! ready bit, integration time, crosstalk and offset calibration having any effect, motion
//! detection (its block reads zero), auto-stop, the sync pin, a second target in a zone, and a
//! command taking time.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The scene: depth per zone in millimetres, row-major as the ULD numbers zones (0 is the first
/// zone of the first row, 63 the last). `None` inside: the default wall at 1200 mm.
pub type DepthFeed = Arc<Mutex<Option<[u16; 64]>>>;

const DEVICE_ID: u8 = 0xF0;
const REVISION_ID: u8 = 0x0C;

/// The page register, at the same index in every page.
const PAGE_SELECT: u16 = 0x7FFF;
/// The host interface, where the ULD leaves the sensor between calls.
const PAGE_HOST: u8 = 2;

// page 0
const GO2_STATUS0: u16 = 0x0006;
const GO2_STATUS1: u16 = 0x0007;
const POWER_MODE: u16 = 0x0009;
const SOFT_RESET: u16 = 0x000A;
const MCU_RUN: u16 = 0x000B;
const MCU_STOP: u16 = 0x0014;
const MCU_STOP_KEY: u16 = 0x0015;
// page 1
const FW_ACCESS: u16 = 0x0006;
const FW_ACCESS_READY: u16 = 0x0021;

const POWER_WAKEUP: u8 = 0x04;
const POWER_SLEEP: u8 = 0x02;
const GO2_READY: u8 = 0x01;
const GO2_HALTED: u8 = 0x80;
/// GO2 status 1 once the host has stopped the MCU (the ULD takes 0x84 or 0x85).
const GO2_STOPPED_BY_HOST: u8 = 0x84;
/// GO2 status 1 while the firmware runs.
const GO2_RUNNING: u8 = 0x01;

// page 2
const UI_SIZE: usize = 0x3000;
const UI_CMD_STATUS: usize = 0x2C00;
const UI_CMD_START: usize = 0x2C04;
/// The packet's last word: `id, kind, length` (big-endian, the bytes before it less 4). Booted
/// firmware leaves its checksum here.
const UI_CMD_WORD: usize = 0x2FFC;
const CMD_WRITE: u8 = 1;
const CMD_READ: u8 = 2;
const CMD_START: u8 = 3;
/// Status byte 1 of a finished command.
const CMD_DONE: u8 = 0x03;
/// Status byte 2 for a packet that does not parse.
const CMD_ERROR: u8 = 0x7F;
/// A frame's status word after the stream count: what `check_data_ready` waits for.
const FRAME_READY: [u8; 3] = [0x05, 0x05, 0x10];

/// Firmware RAM: (page, offset in the image, bytes).
const FW_PAGES: [(u8, usize, usize); 3] = [(0x09, 0, 0x8000), (0x0A, 0x8000, 0x8000), (0x0B, 0x10000, 0x5000)];
const FW_SIZE: usize = 0x15000;

/// A firmware the model recognises, by the CRC-32 of the RAM it boots from, and the checksum it
/// reports at 0x2FFC (the ULD compares it with its own constant).
struct Firmware {
    crc32: u32,
    checksum: u32,
}

const FIRMWARES: &[Firmware] = &[
    // MM1.7, from ST's ULD 1.2.1 (`vl53l8cx_buffers.h`), as it lands: bytes 0x7FFF and 0xFFFF
    // of the image go to the page register, so the RAM there stays 0
    Firmware { crc32: 0x840e_007f, checksum: 0x28c6_adac },
    // the unit tests' stand-in image (`tests::image`)
    #[cfg(test)]
    Firmware { crc32: 0x0f0e_b2f3, checksum: 0x28c6_adac },
];

/// The firmware's data memory, addressed by DCI index.
const DCI_SIZE: usize = 0x10000;
/// Word 2: the size of a frame, which the ULD compares with its own after starting.
const DCI_UI_RANGE: usize = 0x5440;
/// Host bytes 0 and 1: zones per row and per column.
const DCI_ZONE_CONFIG: usize = 0x5450;
/// Host byte 1: the ranging frequency, Hz.
const DCI_FREQ_HZ: usize = 0x5458;
const DCI_OUTPUT_ENABLES: usize = 0xD970;
const DCI_OUTPUT_LIST: usize = 0xD980;
/// The output list's slots, in the ULD's order: start, metadata, common data, ambient, SPAD
/// count, targets detected, signal, sigma, distance, reflectance, target status, motion.
const OUTPUTS: usize = 12;
const SLOT_METADATA: u8 = 1;
const SLOT_AMBIENT: u8 = 3;
const SLOT_SPADS: u8 = 4;
const SLOT_NB_TARGET: u8 = 5;
const SLOT_SIGNAL: u8 = 6;
const SLOT_SIGMA: u8 = 7;
const SLOT_DISTANCE: u8 = 8;
const SLOT_REFLECTANCE: u8 = 9;
const SLOT_STATUS: u8 = 10;
/// A block header of this type ends a list.
const BLOCK_END: u32 = 0xF;

// the scene
const DEFAULT_MM: u16 = 1200;
const MAX_RANGE_MM: u16 = 4000;
const STATUS_VALID: u32 = 5;
const STATUS_NO_TARGET: u32 = 255;
const SILICON_TEMP_C: u8 = 30;
/// Ambient light, kcps per SPAD (raw values are in 1/2048ths).
const AMBIENT_KCPS: u32 = 2;
const SPADS: u32 = 4096;
const REFLECTANCE_PCT: u32 = 50;
/// Signal from a 50 % target at 1 m, kcps per SPAD.
const SIGNAL_KCPS_AT_1M: u64 = 25;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mcu {
    /// Held in soft reset (0x000A bit 1).
    Reset,
    /// The boot ROM, ready for a firmware download.
    Rom,
    /// Stopped for a boot from RAM (0x000B = 0).
    Held,
    /// Running the firmware it booted.
    Firmware,
}
emu_core::snap_enum!(Mcu { Reset, Rom, Held, Firmware });

/// The sensor: its registers, its MCU's memories and the ranging session.
pub struct Vl53l8cx {
    feed: Option<DepthFeed>,
    now_ns: u64,
    // the transaction in progress
    /// SPI: bytes since the chip select.
    pos: u32,
    /// The index of the next data byte.
    index: u16,
    write: bool,
    /// I²C: index bytes still to come in a write.
    i2c_index: u8,
    /// Data has moved in this transaction: no new frame until it ends.
    busy: bool,
    /// The transaction wrote 0x2FFF in page 2: a command, run when it ends.
    posted: bool,
    // the chip
    page: u8,
    /// Every other register, by `page << 16 | index`.
    regs: BTreeMap<u32, u8>,
    fw: Vec<u8>,
    /// Page 2.
    ui: Vec<u8>,
    dci: Vec<u8>,
    mcu: Mcu,
    /// The booted firmware is one the model knows.
    fw_ok: bool,
    /// The host stopped the MCU.
    stopped: bool,
    // ranging
    ranging: bool,
    zones: u8,
    /// The blocks of a frame: (output slot, header).
    outputs: Vec<(u8, u32)>,
    frame_len: u32,
    start_ns: u64,
    period_ns: u64,
    /// Frames since ranging started.
    frames: u64,
}

emu_core::snap_struct!(Vl53l8cx {
    now_ns, pos, index, write, i2c_index, busy, posted, page, regs, mcu, fw_ok, stopped,
    ranging, zones, outputs, frame_len, start_ns, period_ns, frames,
} fixed { fw, ui, dci } skip { feed });

impl Default for Vl53l8cx {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Vl53l8cx {
    /// A sensor at power-on, its boot ROM waiting for firmware. Without a feed it sees a wall
    /// at 1200 mm.
    pub fn new(feed: Option<DepthFeed>) -> Self {
        let mut s = Vl53l8cx {
            feed,
            now_ns: 0,
            pos: 0,
            index: 0,
            write: false,
            i2c_index: 0,
            busy: false,
            posted: false,
            page: PAGE_HOST,
            regs: BTreeMap::new(),
            fw: vec![0; FW_SIZE],
            ui: vec![0; UI_SIZE],
            dci: vec![0; DCI_SIZE],
            mcu: Mcu::Rom,
            fw_ok: false,
            stopped: false,
            ranging: false,
            zones: 0,
            outputs: Vec::new(),
            frame_len: 0,
            start_ns: 0,
            period_ns: 0,
            frames: 0,
        };
        s.regs.insert(POWER_MODE as u32, POWER_WAKEUP);
        s
    }

    /// Where the distances come from from now on.
    pub fn set_feed(&mut self, feed: Option<DepthFeed>) {
        self.feed = feed;
    }

    /// Ranging (started and not stopped or reset).
    pub fn ranging(&self) -> bool {
        self.ranging
    }

    /// Frames since ranging last started.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    fn tick(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
        if !self.busy {
            self.advance();
        }
    }

    fn end_transaction(&mut self) {
        self.busy = false;
        if std::mem::take(&mut self.posted) {
            self.command();
        }
    }

    /// A data byte of the transaction: written, or read, at the index, which then advances.
    fn data_byte(&mut self, mosi: u8) -> u8 {
        let at = self.index;
        self.index = (at + 1) & 0x7FFF;
        if self.write {
            self.write_reg(at, mosi);
            0
        } else {
            self.read_reg(at)
        }
    }

    fn reg(&self, page: u8, at: u16) -> u8 {
        self.regs.get(&((page as u32) << 16 | at as u32)).copied().unwrap_or(0)
    }

    fn read_reg(&self, at: u16) -> u8 {
        if at == PAGE_SELECT {
            return self.page;
        }
        match (self.page, at) {
            (0, 0x0000) => DEVICE_ID,
            (0, 0x0001) => REVISION_ID,
            (0, GO2_STATUS0) => self.go2_status0(),
            (0, GO2_STATUS1) => self.go2_status1(),
            (1, FW_ACCESS_READY) => {
                if self.reg(1, FW_ACCESS) & 1 != 0 { 0x04 } else { 0 }
            }
            (PAGE_HOST, _) => self.ui.get(at as usize).copied().unwrap_or(0),
            (page, _) => match fw_offset(page, at) {
                Some(o) => self.fw[o],
                None => self.reg(page, at),
            },
        }
    }

    fn write_reg(&mut self, at: u16, v: u8) {
        if at == PAGE_SELECT {
            self.page = v;
            return;
        }
        if self.page == PAGE_HOST {
            if let Some(b) = self.ui.get_mut(at as usize) {
                *b = v;
            }
            self.posted |= at as usize == UI_SIZE - 1;
            return;
        }
        if let Some(o) = fw_offset(self.page, at) {
            self.fw[o] = v;
            return;
        }
        self.regs.insert((self.page as u32) << 16 | at as u32, v);
        if self.page == 0 {
            self.control(at, v);
        }
    }

    /// The page-0 registers that do something.
    fn control(&mut self, at: u16, v: u8) {
        match at {
            SOFT_RESET if v & 0x02 != 0 => {
                self.mcu = Mcu::Reset;
                self.stopped = false;
                self.ranging = false;
            }
            SOFT_RESET if self.mcu == Mcu::Reset => self.mcu = Mcu::Rom,
            MCU_RUN if v & 0x01 == 0 => {
                if self.mcu != Mcu::Reset {
                    self.mcu = Mcu::Held;
                    self.ranging = false;
                }
            }
            MCU_RUN if self.mcu == Mcu::Held => self.boot(),
            MCU_STOP if v & 0x01 != 0 => {
                if self.reg(0, MCU_STOP_KEY) == 0x16 {
                    self.stopped = true;
                    self.ranging = false;
                }
            }
            MCU_STOP => self.stopped = false,
            _ => {}
        }
    }

    /// The MCU boots what is in its RAM.
    fn boot(&mut self) {
        let crc = crc32(&self.fw);
        let known = FIRMWARES.iter().find(|f| f.crc32 == crc);
        self.fw_ok = known.is_some();
        self.mcu = Mcu::Firmware;
        self.stopped = false;
        self.ranging = false;
        self.dci.fill(0);
        self.ui.fill(0);
        let checksum = known.map_or(crc, |f| f.checksum);
        self.ui[UI_CMD_WORD..UI_SIZE].copy_from_slice(&checksum.to_be_bytes());
    }

    fn go2_status0(&self) -> u8 {
        let awake = self.reg(0, POWER_MODE) != POWER_SLEEP;
        let ready = awake && matches!(self.mcu, Mcu::Rom | Mcu::Firmware);
        (if ready { GO2_READY } else { 0 }) | if self.stopped { GO2_HALTED } else { 0 }
    }

    fn go2_status1(&self) -> u8 {
        if self.stopped {
            GO2_STOPPED_BY_HOST
        } else if self.mcu == Mcu::Firmware {
            GO2_RUNNING
        } else {
            0
        }
    }

    /// Byte `i` of the data at DCI index `at` as the host sees it (each word byte-reversed).
    fn host_byte(&self, at: usize, i: usize) -> u8 {
        self.dci[at + (i & !3) + 3 - (i & 3)]
    }

    /// The packet ending at 0x2FFF.
    fn command(&mut self) {
        if self.mcu != Mcu::Firmware || !self.fw_ok || self.stopped {
            return; // nothing runs to answer it
        }
        let word = &self.ui[UI_CMD_WORD..UI_SIZE];
        let (id, kind) = (word[0], word[1]);
        let len = u16::from_be_bytes([word[2], word[3]]) as usize;
        let ok = match UI_CMD_WORD.checked_sub(len) {
            Some(start) if start < UI_CMD_STATUS => false,
            Some(start) => match kind {
                CMD_WRITE => self.write_blocks(start),
                CMD_READ => self.read_blocks(start),
                CMD_START => self.start_ranging(),
                _ => false,
            },
            None => false,
        };
        let error = if ok { 0 } else { CMD_ERROR };
        self.ui[UI_CMD_STATUS..UI_CMD_START].copy_from_slice(&[id, CMD_DONE, error, 0]);
    }

    /// Kind 1: blocks from `start` up to the end marker before the command word, into memory.
    fn write_blocks(&mut self, start: usize) -> bool {
        let end = UI_CMD_WORD - 4;
        let mut p = start;
        while p < end {
            let h = be32(&self.ui[p..]);
            let (at, n) = (block_idx(h), block_len(h));
            let data = p + 4..p + 4 + n;
            if h & 0xF == BLOCK_END || data.end > end || at + n > DCI_SIZE {
                return false;
            }
            self.dci[at..at + n].copy_from_slice(&self.ui[data.clone()]);
            p = data.end;
        }
        p == end && be32(&self.ui[end..]) & 0xF == BLOCK_END
    }

    /// Kind 2: the headers from `start` up to the end marker; each block, header first, to
    /// 0x2C04, then an end marker.
    fn read_blocks(&mut self, start: usize) -> bool {
        let end = UI_CMD_WORD - 4;
        let mut wanted = Vec::new();
        let mut p = start;
        while p < end {
            let h = be32(&self.ui[p..]);
            if h & 0xF == BLOCK_END {
                return false;
            }
            wanted.push(h);
            p += 4;
        }
        if p != end || be32(&self.ui[end..]) & 0xF != BLOCK_END {
            return false;
        }
        let mut out = UI_CMD_START;
        for h in wanted {
            let (at, n) = (block_idx(h), block_len(h));
            if at + n > DCI_SIZE || out + 4 + n > UI_SIZE {
                return false;
            }
            self.ui[out..out + 4].copy_from_slice(&h.to_be_bytes());
            self.ui[out + 4..out + 4 + n].copy_from_slice(&self.dci[at..at + n]);
            out += 4 + n;
        }
        // the end marker and a spare word, as far as the area goes (the ULD reads both)
        for (i, b) in [0, 0, 0, BLOCK_END as u8, 0, 0, 0, 0].into_iter().enumerate() {
            if let Some(x) = self.ui.get_mut(out + i) {
                *x = b;
            }
        }
        true
    }

    /// Kind 3: the frame layout from the output list and enables, the period, and no frame yet.
    fn start_ranging(&mut self) -> bool {
        let zones = self.host_byte(DCI_ZONE_CONFIG, 0) as usize * self.host_byte(DCI_ZONE_CONFIG, 1) as usize;
        if zones != 16 && zones != 64 {
            return false;
        }
        let mut outputs = Vec::new();
        // the status word, a spare word, the frame header
        let mut len = 12;
        for slot in 0..OUTPUTS {
            let h = be32(&self.dci[DCI_OUTPUT_LIST + 4 * slot..]);
            let enables = be32(&self.dci[DCI_OUTPUT_ENABLES + 4 * (slot / 32)..]);
            if h == 0 || enables >> (slot % 32) & 1 == 0 {
                continue;
            }
            if block_idx(h) + block_len(h) > DCI_SIZE {
                return false;
            }
            outputs.push((slot as u8, h));
            len += 4 + block_len(h);
        }
        // two spare words, the frame footer
        len += 12;
        if len > UI_CMD_STATUS {
            return false;
        }
        self.dci[DCI_UI_RANGE + 8..DCI_UI_RANGE + 12].copy_from_slice(&(len as u32).to_be_bytes());
        let hz = self.host_byte(DCI_FREQ_HZ, 1).clamp(1, if zones == 64 { 15 } else { 60 });
        self.period_ns = 1_000_000_000 / hz as u64;
        self.zones = zones as u8;
        self.outputs = outputs;
        self.frame_len = len as u32;
        // no frame yet: the ULD waits for a stream count other than 255
        self.ui[..4].copy_from_slice(&[0xFF, 0, 0, 0]);
        self.start_ns = self.now_ns;
        self.frames = 0;
        self.ranging = true;
        true
    }

    /// Publish the latest frame that is due.
    fn advance(&mut self) {
        if !self.ranging || self.period_ns == 0 {
            return;
        }
        let due = self.now_ns.saturating_sub(self.start_ns) / self.period_ns;
        if due > self.frames {
            self.frames = due;
            self.publish(due - 1);
        }
    }

    /// Frame `n`: each block into memory, where the firmware keeps it, then the stream.
    fn publish(&mut self, n: u64) {
        let ranges = self.ranges(self.zones as usize);
        let outputs = std::mem::take(&mut self.outputs);
        for &(slot, h) in &outputs {
            let mut data = results(slot, h, &ranges);
            swap_words(&mut data);
            let at = block_idx(h);
            self.dci[at..at + data.len()].copy_from_slice(&data);
        }
        let len = self.frame_len as usize;
        // the frame number where the ULD looks: host bytes 0-1 of the word, big-endian
        let id = (n as u16).to_be_bytes();
        let tag = [0, 0, id[1], id[0]];
        self.ui[..4].copy_from_slice(&[(n % 255) as u8, FRAME_READY[0], FRAME_READY[1], FRAME_READY[2]]);
        self.ui[4..8].fill(0);
        self.ui[8..12].copy_from_slice(&tag);
        let mut p = 12;
        for &(_, h) in &outputs {
            let (at, bytes) = (block_idx(h), block_len(h));
            self.ui[p..p + 4].copy_from_slice(&h.to_be_bytes());
            self.ui[p + 4..p + 4 + bytes].copy_from_slice(&self.dci[at..at + bytes]);
            p += 4 + bytes;
        }
        self.ui[p..len - 4].fill(0);
        self.ui[len - 4..len].copy_from_slice(&tag);
        self.outputs = outputs;
    }

    /// The target in each zone, if it has one.
    fn ranges(&self, zones: usize) -> Vec<Option<u16>> {
        let depth = self
            .feed
            .as_ref()
            .and_then(|f| match f.lock() {
                Ok(g) => *g,
                Err(e) => *e.into_inner(),
            })
            .unwrap_or([DEFAULT_MM; 64]);
        let seen = |d: u16| (d != 0 && d <= MAX_RANGE_MM).then_some(d);
        if zones == 64 {
            return depth.iter().map(|&d| seen(d)).collect();
        }
        (0..16)
            .map(|z| {
                let (r, c) = (z / 4 * 2, z % 4 * 2);
                let hits: Vec<u32> = [r * 8 + c, r * 8 + c + 1, (r + 1) * 8 + c, (r + 1) * 8 + c + 1]
                    .into_iter()
                    .filter_map(|i| seen(depth[i]))
                    .map(u32::from)
                    .collect();
                (!hits.is_empty()).then(|| (hits.iter().sum::<u32>() / hits.len() as u32) as u16)
            })
            .collect()
    }
}

/// One block of a frame in host order (as the ULD has it after swapping), for output `slot`.
/// Element `e` of a per-target block is target `e % per_zone` of zone `e / per_zone`.
fn results(slot: u8, h: u32, ranges: &[Option<u16>]) -> Vec<u8> {
    let mut data = vec![0u8; block_len(h)];
    let width = (h & 0xF) as usize;
    let count = (h >> 4 & 0xFFF) as usize;
    let per_zone = (count / ranges.len()).max(1);
    let target = |e: usize| if e.is_multiple_of(per_zone) { ranges.get(e / per_zone).copied().flatten() } else { None };
    let mut put = |e: usize, v: u32| {
        if (1..=4).contains(&width) && (e + 1) * width <= data.len() {
            data[e * width..(e + 1) * width].copy_from_slice(&v.to_le_bytes()[..width]);
        }
    };
    match slot {
        SLOT_AMBIENT => (0..count).for_each(|e| put(e, AMBIENT_KCPS << 11)),
        SLOT_SPADS => (0..count).for_each(|e| put(e, SPADS)),
        SLOT_NB_TARGET => (0..count.min(ranges.len())).for_each(|e| put(e, ranges[e].is_some() as u32)),
        SLOT_STATUS => {
            (0..count).for_each(|e| put(e, if target(e).is_some() { STATUS_VALID } else { STATUS_NO_TARGET }))
        }
        SLOT_SIGNAL | SLOT_SIGMA | SLOT_DISTANCE | SLOT_REFLECTANCE => {
            for e in 0..count {
                let Some(d) = target(e) else { continue };
                let d = d as u64;
                put(e, match slot {
                    SLOT_SIGNAL => (SIGNAL_KCPS_AT_1M * 2048 * 1_000_000 / (d * d)).min(u32::MAX as u64) as u32,
                    SLOT_SIGMA => (128 + d * 8 / 25) as u32, // 1 mm + 1 mm per 40 cm, in 1/128 mm
                    SLOT_DISTANCE => d as u32 * 4,
                    _ => REFLECTANCE_PCT * 2,
                });
            }
        }
        SLOT_METADATA if data.len() > 8 => data[8] = SILICON_TEMP_C,
        _ => {} // start, common data, motion: zeros
    }
    data
}

/// Where index `at` of firmware page `page` is in the image.
fn fw_offset(page: u8, at: u16) -> Option<usize> {
    FW_PAGES.iter().find(|p| p.0 == page && (at as usize) < p.2).map(|p| p.1 + at as usize)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn block_idx(h: u32) -> usize {
    (h >> 16) as usize
}

/// The bytes of a block's data: `size` elements of `type` bytes for types 1-12, else `size` bytes.
fn block_len(h: u32) -> usize {
    let (kind, size) = ((h & 0xF) as usize, (h >> 4 & 0xFFF) as usize);
    if (1..0xD).contains(&kind) { kind * size } else { size }
}

/// The ULD's `SwapBuffer`: every whole 32-bit word byte-reversed (host order to the sensor's).
fn swap_words(b: &mut [u8]) {
    b.as_chunks_mut::<4>().0.iter_mut().for_each(|w| w.reverse());
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32 (IEEE 802.3, as zlib's).
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

impl crate::spi::SpiDevice for Vl53l8cx {
    fn select(&mut self, _active: bool) {
        self.end_transaction();
        self.pos = 0;
    }

    fn transfer(&mut self, mosi: u8) -> u8 {
        let n = self.pos;
        self.pos = n.saturating_add(1);
        self.busy = true;
        match n {
            0 => {
                self.write = mosi & 0x80 != 0;
                self.index = (mosi as u16 & 0x7F) << 8;
                0
            }
            1 => {
                self.index |= mosi as u16;
                0
            }
            _ => self.data_byte(mosi),
        }
    }

    fn clock(&mut self, now_ns: u64) {
        self.tick(now_ns);
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

impl crate::i2c::I2cDevice for Vl53l8cx {
    fn start(&mut self, read: bool) -> bool {
        self.write = !read;
        self.i2c_index = if read { 0 } else { 2 };
        true
    }

    fn write(&mut self, byte: u8) -> bool {
        self.busy = true;
        match self.i2c_index {
            2 => {
                self.index = (byte as u16 & 0x7F) << 8;
                self.i2c_index = 1;
            }
            1 => {
                self.index |= byte as u16;
                self.i2c_index = 0;
            }
            _ => {
                self.data_byte(byte);
            }
        }
        true
    }

    fn read(&mut self) -> u8 {
        self.busy = true;
        self.data_byte(0)
    }

    fn stop(&mut self) {
        self.end_transaction();
    }

    fn clock(&mut self, now_ns: u64) {
        self.tick(now_ns);
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spi::SpiDevice;

    const MS: u64 = 1_000_000;
    const UI_CMD_END: u16 = 0x2FFF;

    /// The unit tests' firmware (its CRC-32, as it lands, is in [`FIRMWARES`]).
    fn image() -> Vec<u8> {
        (0..FW_SIZE as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
    }

    /// A block header as the ULD writes them: index, size, type.
    fn header(idx: u16, size: u16, kind: u8) -> u32 {
        (idx as u32) << 16 | (size as u32) << 4 | kind as u32
    }

    /// The host side, framed as Pollen's `vendor/platform.c` frames spidev transfers (the index
    /// big-endian, bit 15 for a write, chunks of 4094 bytes), with the ULD's helpers on top.
    struct Host {
        dev: Vl53l8cx,
        now: u64,
    }

    impl Host {
        fn new(feed: Option<DepthFeed>) -> Self {
            Host { dev: Vl53l8cx::new(feed), now: 0 }
        }
        fn xfer(&mut self, out: &[u8]) -> Vec<u8> {
            self.dev.select(true);
            let back = out
                .iter()
                .map(|&b| {
                    SpiDevice::clock(&mut self.dev, self.now);
                    self.dev.transfer(b)
                })
                .collect();
            self.dev.select(false);
            back
        }
        fn wr(&mut self, reg: u16, data: &[u8]) {
            for (n, chunk) in data.chunks(4094).enumerate() {
                let mut out = ((reg + (n * 4094) as u16) | 0x8000).to_be_bytes().to_vec();
                out.extend_from_slice(chunk);
                self.xfer(&out);
            }
        }
        fn rd(&mut self, reg: u16, n: usize) -> Vec<u8> {
            let mut out = (reg & 0x7FFF).to_be_bytes().to_vec();
            out.resize(n + 2, 0);
            self.xfer(&out)[2..].to_vec()
        }
        fn wr8(&mut self, reg: u16, v: u8) {
            self.wr(reg, &[v]);
        }
        fn rd8(&mut self, reg: u16) -> u8 {
            self.rd(reg, 1)[0]
        }
        fn wait_ms(&mut self, ms: u64) {
            self.now += ms * MS;
        }
        /// `_vl53l8cx_poll_for_answer`: true when it saw the value (no timeout or MCU error).
        fn poll(&mut self, size: usize, pos: usize, reg: u16, mask: u8, want: u8) -> bool {
            for _ in 0..200 {
                let b = self.rd(reg, size);
                self.wait_ms(10);
                if size >= 4 && b[2] >= 0x7F {
                    return false;
                }
                if b[pos] & mask == want {
                    return true;
                }
            }
            false
        }
        fn dci_read(&mut self, index: u16, size: u16) -> Vec<u8> {
            let mut cmd = header(index, size, 0).to_be_bytes().to_vec();
            cmd.extend([0, 0, 0, 0x0F, 0, 0x02, 0, 0x08]);
            self.wr(UI_CMD_END - 11, &cmd);
            assert!(self.poll(4, 1, 0x2C00, 0xFF, 0x03), "DCI read {index:#x}");
            let mut back = self.rd(0x2C04, size as usize + 12);
            swap_words(&mut back);
            back[4..4 + size as usize].to_vec()
        }
        fn dci_write(&mut self, index: u16, data: &[u8]) {
            let size = data.len() as u16;
            let mut buf = header(index, size, 0).to_be_bytes().to_vec();
            let mut d = data.to_vec();
            swap_words(&mut d);
            buf.extend(d);
            buf.extend([0, 0, 0, 0x0F, 0x05, 0x01]);
            buf.extend((size + 8).to_be_bytes());
            self.wr(UI_CMD_END - (size + 12) + 1, &buf);
            assert!(self.poll(4, 1, 0x2C00, 0xFF, 0x03), "DCI write {index:#x}");
        }
        /// A packet of blocks (index, type, host-order data) as a kind-1 command `id`.
        fn upload(&mut self, id: u8, blocks: &[(u16, u8, Vec<u8>)]) {
            let mut buf = Vec::new();
            for (idx, kind, data) in blocks {
                let size = if *kind == 0 { data.len() } else { data.len() / *kind as usize };
                buf.extend(header(*idx, size as u16, *kind).to_be_bytes());
                let mut d = data.clone();
                swap_words(&mut d);
                buf.extend(d);
            }
            buf.extend([0, 0, 0, 0x0F, id, CMD_WRITE]);
            buf.extend((buf.len() as u16 - 2).to_be_bytes());
            self.wr(0x3000 - buf.len() as u16, &buf);
            assert!(self.poll(4, 1, 0x2C00, 0xFF, 0x03), "upload {id}");
        }

        /// `vl53l8cx_is_alive`.
        fn is_alive(&mut self) -> bool {
            self.wr8(0x7FFF, 0x00);
            let (id, rev) = (self.rd8(0), self.rd8(1));
            self.wr8(0x7FFF, 0x02);
            (id, rev) == (0xF0, 0x0C)
        }

        /// `vl53l8cx_init`, with `fw` for the firmware and a short stand-in for ST's default
        /// configuration (zone config, frequency and ranging mode as ST ships them). Returns the
        /// checksum the firmware reported.
        fn init(&mut self, fw: &[u8]) -> u32 {
            // SW reboot
            for (r, v) in [(0x7FFF, 0x00), (0x0009, 0x04), (0x000F, 0x40), (0x000A, 0x03)] {
                self.wr8(r, v);
            }
            self.rd8(0x7FFF);
            for (r, v) in [
                (0x000C, 0x01), (0x0101, 0x00), (0x0102, 0x00), (0x010A, 0x01), (0x4002, 0x01),
                (0x4002, 0x00), (0x010A, 0x03), (0x0103, 0x01), (0x000C, 0x00), (0x000F, 0x43),
            ] {
                self.wr8(r, v);
            }
            self.wait_ms(1);
            self.wr8(0x000F, 0x40);
            self.wr8(0x000A, 0x01);
            self.wait_ms(100);
            self.wr8(0x7FFF, 0x00);
            assert!(self.poll(1, 0, 0x06, 0xFF, 1), "boot ROM ready");
            self.wr8(0x000E, 0x01);
            self.wr8(0x7FFF, 0x02);
            // FW access
            self.wr8(0x7FFF, 0x01);
            self.wr8(0x06, 0x01);
            assert!(self.poll(1, 0, 0x21, 0xFF, 0x04), "FW access");
            self.wr8(0x7FFF, 0x00);
            self.wr8(0x7FFF, 0x01);
            self.wr8(0x20, 0x07);
            self.wr8(0x20, 0x06);
            // download, reset and boot
            for (page, at, n) in FW_PAGES {
                self.wr8(0x7FFF, page);
                self.wr(0, &fw[at..at + n]);
            }
            self.wr8(0x7FFF, 0x01);
            self.wr8(0x06, 0x03);
            self.wait_ms(5);
            self.wr8(0x7FFF, 0x00);
            self.wr8(0x0C, 0x01);
            for (r, v) in [(0x114, 0x00), (0x115, 0x00), (0x116, 0x42), (0x117, 0x00), (0x0B, 0x00)] {
                self.wr8(r, v);
            }
            self.wr8(0x0C, 0x00);
            self.wr8(0x0B, 0x01);
            let booted = (0..500).any(|_| {
                let s0 = self.rd8(0x06);
                let ok = (s0 & 0x80 != 0 && self.rd8(0x07) & 1 != 0) || s0 & 1 != 0;
                self.wait_ms(1);
                ok
            });
            assert!(booted, "MCU boot");
            self.wr8(0x7FFF, 0x02);
            let mut sum = self.rd(0x2FFC, 4);
            swap_words(&mut sum);
            let checksum = u32::from_le_bytes(sum.try_into().unwrap());
            if checksum != 0x28c6_adac {
                return checksum;
            }
            // NVM: the calibration blocks ST's GET_NVM_CMD names, read and sent back as offsets
            let nvm = [
                (0x5400, 4, 0), (0x9E14, 12, 0), (0x9E20, 20, 0), (0x9E34, 4, 0),
                (0x9E38, 64, 4), (0x9F38, 64, 2), (0x9FB8, 16, 0), (0x9FC8, 16, 0),
            ];
            let mut cmd: Vec<u8> = nvm.iter().flat_map(|&(i, s, k)| header(i, s, k).to_be_bytes()).collect();
            cmd.extend([0, 0, 0, 0x0F, 0x02, 0x02, 0x00, 0x24]);
            self.wr(0x2FD8, &cmd);
            assert!(self.poll(4, 0, 0x2C00, 0xFF, 2), "NVM");
            let offsets = self.rd(0x2C04, 492);
            assert_eq!(be32(&offsets[8..]), header(0x9E14, 12, 0), "the NVM answer starts with its headers");
            assert_eq!(be32(&offsets[488..]) & 0xF, BLOCK_END);
            let mut off = offsets[8..488].to_vec();
            off.extend([0, 0, 0, 0x0F, 0x03, 0x01, 0x01, 0xE4]);
            self.wr(0x2E18, &off);
            assert!(self.poll(4, 1, 0x2C00, 0xFF, 0x03), "offsets");
            // the default configuration's first blocks, in host order
            self.upload(0, &[
                (0x5450, 0, vec![4, 4, 4, 0, 8, 8, 0, 0]),
                (0xAD30, 0, vec![3, 3, 1, 2, 0, 3, 0, 0]),
                (0x5458, 0, vec![0, 1, 0x1A, 4]),
            ]);
            self.dci_write(0xDB80, &[1, 0, 1, 0]); // pipe control
            self.dci_write(0xD964, &1u32.to_le_bytes()); // single range
            checksum
        }

        /// `vl53l8cx_set_resolution(64)` without the offset and crosstalk resends, then
        /// `set_ranging_frequency_hz(hz)`.
        fn configure(&mut self, hz: u8) {
            let mut dss = self.dci_read(0xAD38, 16);
            (dss[4], dss[6], dss[9]) = (16, 16, 1);
            self.dci_write(0xAD38, &dss);
            let mut zone = self.dci_read(0x5450, 8);
            assert_eq!(zone[0] * zone[1], 16, "the default configuration is 4x4");
            (zone[0], zone[1], zone[4], zone[5]) = (8, 8, 4, 4);
            self.dci_write(0x5450, &zone);
            let mut freq = self.dci_read(0x5458, 4);
            assert_eq!(freq[1], 1, "1 Hz by default");
            freq[1] = hz;
            self.dci_write(0x5458, &freq);
            assert_eq!(self.dci_read(0x5458, 4)[1], hz, "read back");
        }

        /// `vl53l8cx_start_ranging` with `tofd`'s outputs (distance and target status) or all of
        /// them. Returns the frame size the ULD expects.
        fn start(&mut self, all: bool) -> u32 {
            let zone = self.dci_read(0x5450, 8);
            let res = zone[0] as u16 * zone[1] as u16;
            let enable = if all { 0xFFF } else { 7 | 1 << 8 | 1 << 10 };
            let list = [
                0x0000_000D, 0x54B4_00C0, 0x54C0_0040, 0x54D0_0104, 0x55D0_0404, 0xDB84_0401,
                0xDBC4_0404, 0xDEC4_0402, 0xDF44_0402, 0xE044_0401, 0xE084_0401, 0xD858_08C0u32,
            ];
            let mut size = 0u32;
            let mut out = Vec::new();
            for (i, &h) in list.iter().enumerate() {
                let mut h = h;
                if enable >> i & 1 != 0 {
                    let kind = h & 0xF;
                    if (1..0xD).contains(&kind) {
                        h = h & !0xFFF0 | (res as u32) << 4;
                        size += kind * res as u32;
                    } else {
                        size += h >> 4 & 0xFFF;
                    }
                    size += 4;
                }
                out.extend(h.to_le_bytes());
            }
            size += 24;
            self.dci_write(0xD980, &out);
            let config: Vec<u8> = [size, 13].iter().flat_map(|v| v.to_le_bytes()).collect();
            self.dci_write(0xD968, &config);
            let en: Vec<u8> = [enable, 0, 0, 0xC000_0000u32].iter().flat_map(|v| v.to_le_bytes()).collect();
            self.dci_write(0xD970, &en);
            self.wr8(0x7FFF, 0x00);
            self.wr8(0x09, 0x05);
            self.wr8(0x7FFF, 0x02);
            self.wr(UI_CMD_END - 3, &[0x00, 0x03, 0x00, 0x00]);
            assert!(self.poll(4, 1, 0x2C00, 0xFF, 0x03), "start");
            let ui = self.dci_read(0x5440, 12);
            assert_eq!(u16::from_le_bytes([ui[8], ui[9]]) as u32, size, "the frame size agrees");
            assert_eq!(self.dci_read(0xE0C4, 8)[6], 0, "no laser safety fault");
            size
        }

        /// `vl53l8cx_check_data_ready`.
        fn data_ready(&mut self, streamcount: &mut u8) -> bool {
            let b = self.rd(0, 4);
            let ready = b[0] != *streamcount && b[0] != 255 && b[1] == 0x05 && b[2] & 0x05 == 0x05
                && b[3] & 0x10 == 0x10;
            if ready {
                *streamcount = b[0];
            }
            ready
        }

        /// `vl53l8cx_get_ranging_data`, raw: each block (index to host-order data).
        fn frame(&mut self, size: u32) -> BTreeMap<u16, Vec<u8>> {
            let mut b = self.rd(0, size as usize);
            swap_words(&mut b);
            let mut blocks = BTreeMap::new();
            let mut i = 16;
            while i < size as usize {
                let h = u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
                let n = block_len(h);
                if block_idx(h) != 0 {
                    blocks.insert(block_idx(h) as u16, b[i + 4..i + 4 + n].to_vec());
                }
                i += 4 + n;
            }
            let at = size as usize - 4;
            assert_eq!([b[8], b[9]], [b[at], b[at + 1]], "header and footer agree");
            blocks
        }

        /// Wait for a frame, as `tofd` does (polling every 10 ms), and read it.
        fn next(&mut self, size: u32, streamcount: &mut u8) -> BTreeMap<u16, Vec<u8>> {
            for _ in 0..1000 {
                if self.data_ready(streamcount) {
                    return self.frame(size);
                }
                self.wait_ms(10);
            }
            panic!("no frame");
        }

        /// `vl53l8cx_stop_ranging`.
        fn stop(&mut self) {
            self.rd(0x2FFC, 4);
            self.wr8(0x7FFF, 0x00);
            self.wr8(0x15, 0x16);
            self.wr8(0x14, 0x01);
            assert!(self.poll(1, 0, 0x06, 0x80, 0x80), "MCU stop");
            assert!(matches!(self.rd8(0x07), 0x84 | 0x85));
            self.wr8(0x14, 0x00);
            self.wr8(0x15, 0x00);
            self.wr8(0x09, 0x04);
            self.wr8(0x7FFF, 0x02);
        }
    }

    fn distances(f: &BTreeMap<u16, Vec<u8>>) -> Vec<i16> {
        f[&0xDF44].chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]]) / 4).collect()
    }

    #[test]
    fn the_probe_reads_a_vl53l8cx_and_leaves_page_2() {
        let mut h = Host::new(None);
        h.wr8(0x7FFF, 0x00);
        assert_eq!(h.rd(0x0000, 2), [0xF0, 0x0C], "device and revision in one read");
        h.wr8(0x7FFF, 0x02);
        assert_eq!(h.rd8(0x7FFF), 0x02);
        assert!(h.is_alive());
    }

    #[test]
    fn the_uld_sequence_brings_it_up_and_streams_the_feed() {
        let feed: DepthFeed = Arc::new(Mutex::new(None));
        let mut h = Host::new(Some(feed.clone()));
        assert!(h.is_alive());
        assert_eq!(h.init(&image()), 0x28c6_adac);
        h.configure(15);
        let size = h.start(false);
        assert_eq!(size, 252, "distance and status at 8x8: tofd's ~250 bytes");
        let mut count = 255;

        let f = h.next(size, &mut count);
        assert!(distances(&f).iter().all(|&d| d == 1200), "no scene: a wall at 1200 mm");
        assert!(f[&0xE084].iter().all(|&s| s == 5));
        let first = count;

        let mut depth = [0u16; 64];
        for (i, d) in depth.iter_mut().enumerate() {
            *d = 300 + 10 * i as u16;
        }
        depth[5] = 0; // no return
        depth[6] = 4500; // beyond the range
        *feed.lock().unwrap() = Some(depth);
        let t = h.now;
        let f = h.next(size, &mut count);
        assert_eq!(count, first + 1, "the next frame");
        assert!(h.now - t <= 70 * MS, "within a 15 Hz period");
        let d = distances(&f);
        for i in 0..64 {
            let want = if i == 5 || i == 6 { (0, 255) } else { (depth[i] as i16, 5) };
            assert_eq!((d[i], f[&0xE084][i]), want, "zone {i}");
        }
        assert_eq!(f.len(), 4, "metadata, common data, distance, status");

        h.stop();
        assert!(!h.dev.ranging());
        h.wait_ms(500);
        assert!(!h.data_ready(&mut count), "no frames once stopped");
    }

    #[test]
    fn frames_come_at_the_frequency_in_virtual_time() {
        let mut h = Host::new(None);
        h.init(&image());
        h.configure(10);
        let size = h.start(false);
        let mut count = 255;
        let t0 = h.now;
        h.next(size, &mut count);
        let t1 = h.now;
        for _ in 0..9 {
            h.next(size, &mut count);
        }
        assert_eq!(h.dev.frames(), 10);
        let period = (h.now - t1) / 9;
        assert!((95 * MS..=105 * MS).contains(&period), "10 Hz: {period} ns");
        assert!(t1 - t0 <= 110 * MS);
        // a frame due in the middle of a read waits for the read to end
        let before = h.rd(0, 4)[0];
        h.dev.select(true);
        h.dev.transfer(0x00);
        h.dev.transfer(0x00);
        SpiDevice::clock(&mut h.dev, h.now + 300 * MS);
        assert_eq!(h.dev.transfer(0), before, "same frame within a transaction");
        h.dev.select(false);
        h.now += 300 * MS;
        assert_ne!(h.rd(0, 4)[0], before);
    }

    #[test]
    fn every_output_and_four_by_four() {
        let mut h = Host::new(Some(Arc::new(Mutex::new(Some([800; 64])))));
        h.init(&image());
        let mut freq = h.dci_read(0x5458, 4);
        freq[1] = 30;
        h.dci_write(0x5458, &freq);
        let size = h.start(true);
        let mut count = 255;
        let f = h.next(size, &mut count);
        assert_eq!(f[&0xDF44].len(), 32, "16 zones of i16");
        assert!(f[&0xDF44].chunks(2).all(|c| i16::from_le_bytes([c[0], c[1]]) / 4 == 800));
        assert!(f[&0xDB84].iter().all(|&n| n == 1), "one target per zone");
        let signal = u32::from_le_bytes(f[&0xDBC4][..4].try_into().unwrap()) / 2048;
        assert!((30..50).contains(&signal), "signal at 80 cm: {signal} kcps");
        assert_eq!(f[&0xE044][0] / 2, 50, "reflectance");
        assert_eq!(f[&0x54B4][8], 30, "silicon temperature");
        assert_eq!(f.len(), 11);
    }

    #[test]
    fn an_unknown_firmware_fails_the_checksum_and_answers_nothing() {
        let mut h = Host::new(None);
        let mut fw = image();
        fw[0x1234] ^= 1;
        let sum = h.init(&fw);
        assert_ne!(sum, 0x28c6_adac);
        h.wr(0x2FD8 + 32, &[0, 0, 0, 0x0F, 0x02, 0x02, 0x00, 0x04]);
        assert_eq!(h.rd(0x2C00, 4), [0; 4], "no answer from firmware the model does not know");
    }

    #[test]
    fn a_packet_that_does_not_parse_is_an_mcu_error() {
        let mut h = Host::new(None);
        h.init(&image());
        // a block running past the end marker
        h.wr(0x2FF0, &[0x54, 0x50, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0x0F, 0x05, 0x01, 0x00, 0x0C]);
        assert_eq!(h.rd(0x2C00, 4), [0x05, 0x03, 0x7F, 0x00]);
    }

    #[test]
    fn i2c_answers_the_same_registers() {
        use crate::i2c::I2cDevice;
        let mut d = Vl53l8cx::new(None);
        d.start(false);
        for b in [0x7F, 0xFF, 0x00] {
            d.write(b);
        }
        d.stop();
        d.start(false);
        d.write(0x00);
        d.write(0x00);
        d.start(true);
        assert_eq!([d.read(), d.read()], [0xF0, 0x0C]);
        d.stop();
    }

    #[test]
    fn a_snapshot_keeps_the_session() {
        let mut h = Host::new(None);
        h.init(&image());
        h.configure(15);
        let size = h.start(false);
        let mut count = 255;
        h.next(size, &mut count);
        let mut w = emu_core::snap::W::default();
        emu_core::snap::Snap::save(&h.dev, &mut w);
        let mut copy = Vl53l8cx::new(None);
        emu_core::snap::Snap::load(&mut copy, &mut emu_core::snap::R::new(&w.0)).unwrap();
        let mut h2 = Host { dev: copy, now: h.now };
        let mut count2 = count;
        let a = h.next(size, &mut count);
        let b = h2.next(size, &mut count2);
        assert_eq!((a, count), (b, count2));
    }
}
