//! Synopsys DesignWare Mobile Storage Host as on the JH7110 (`starfive,jh7110-mmc`, Linux
//! `dw_mmc` + `dw_mmc-starfive`): SDIO0 (0x16010000, the Wi-Fi slot) and SDIO1
//! (0x16020000, the microSD slot), 32-word FIFOs, 32-bit IDMAC descriptors.
//!
//! Adapted from sbc-emu's RK3288 model (`rockchip-rk3288/src/dwmmc.rs`) for SD cards, with
//! SDIO cards added (the Wi-Fi module on SDIO0): CMD5/CMD3/CMD7, CMD52 and CMD53 data through
//! the IDMAC or the FIFO, and the card interrupt (DAT[1]) as RINTSTS bit 16 while it is asserted.
//! Commands complete when they are written (CMD with START): the response, the data phase
//! and the interrupts (CMD_DONE, DATA_OVER, IDMAC RI/TI) are all raised at once. Linux
//! moves block data with the IDMAC; short transfers (the SD SCR) go through the FIFO.
use crate::sdio::SdioCard;
use emu_core::disk::Disk;
use emu_core::sdcard::{Data, Reply, Response, SdCard, OUT_OF_RANGE};
use emu_core::FlatRam;
use std::collections::VecDeque;

pub const SIZE: u64 = 0x4000;

const CTRL: usize = 0x000;
const BYTCNT: usize = 0x020;
const INTMASK: usize = 0x024;
const CMDARG: usize = 0x028;
const CMD: usize = 0x02c;
const RESP0: usize = 0x030;
const MINTSTS: usize = 0x040;
const RINTSTS: usize = 0x044;
const STATUS: usize = 0x048;
const FIFOTH: usize = 0x04c;
const CDETECT: usize = 0x050;
const WRTPRT: usize = 0x054;
const TCBCNT: usize = 0x05c;
const TBBCNT: usize = 0x060;
const VERID: usize = 0x06c;
const HCON: usize = 0x070;
const BMOD: usize = 0x080;
const DBADDR: usize = 0x088;
const IDSTS: usize = 0x08c;
const IDINTEN: usize = 0x090;
const DSCADDR: usize = 0x094;
const BUFADDR: usize = 0x098;
/// Data FIFO (2.40a and later).
const DATA: usize = 0x200;

// CTRL
const CTRL_RESET: u32 = 1 << 0;
const CTRL_FIFO_RESET: u32 = 1 << 1;
const CTRL_DMA_RESET: u32 = 1 << 2;
const CTRL_INT_ENABLE: u32 = 1 << 4;
const CTRL_USE_IDMAC: u32 = 1 << 25;
// CMD
const CMD_START: u32 = 1 << 31;
const CMD_UPD_CLK: u32 = 1 << 21;
const CMD_SEND_STOP: u32 = 1 << 12;
const CMD_DAT_WR: u32 = 1 << 10;
const CMD_DAT_EXP: u32 = 1 << 9;
const CMD_RESP_EXP: u32 = 1 << 6;
// RINTSTS / INTMASK
const INT_ACD: u32 = 1 << 14;
const INT_SDIO: u32 = 1 << 16;
const BLKSIZ: usize = 0x01c;
const INT_EBE: u32 = 1 << 15;
const INT_DRTO: u32 = 1 << 9;
const INT_RTO: u32 = 1 << 8;
const INT_RXDR: u32 = 1 << 5;
const INT_TXDR: u32 = 1 << 4;
const INT_DATA_OVER: u32 = 1 << 3;
const INT_CMD_DONE: u32 = 1 << 2;
// BMOD
const BMOD_SWRESET: u32 = 1 << 0;
const BMOD_ENABLE: u32 = 1 << 7;
// IDSTS / IDINTEN
const IDMAC_TI: u32 = 1 << 0;
const IDMAC_RI: u32 = 1 << 1;
const IDMAC_FBE: u32 = 1 << 2;
const IDMAC_DU: u32 = 1 << 4;
const IDMAC_NI: u32 = 1 << 8;
const IDMAC_AI: u32 = 1 << 9;
// Descriptor DES0
const DES0_LD: u32 = 1 << 2;
const DES0_CH: u32 = 1 << 4;
const DES0_ER: u32 = 1 << 5;
const DES0_OWN: u32 = 1 << 31;

/// Largest transfer accepted through the FIFO (PIO and SDIO; Linux's request limit is far
/// below); larger byte counts are refused instead of sizing a host buffer from a guest
/// register.
const MAX_TRANSFER: usize = 16 << 20;
/// Largest block transfer through the IDMAC: U-Boot reads up to 65535 blocks in one command
/// (its `b_max`; StarFive's U-Boot loads an 18.7 MB initrd that way).
const MAX_BLOCK_DMA: usize = 65535 * 512;
/// VERID: 2.70a.
const VERSION: u32 = 0x5342_270a;
/// HCON: one SD/MMC slot, AHB, 32-bit host data, 32-bit addresses, internal DMA.
const HCONFIG: u32 = 1 | 1 << 6 | 1 << 7 | 0x1f << 10;

/// The card in the slot: an SD card (SDHC/SDXC model of `emu_core::sdcard`).
pub struct Card(pub SdCard);

impl Card {
    pub fn new(disk: Option<Box<dyn Disk>>) -> Self {
        let mut card = SdCard::new(disk);
        card.trace = std::env::var_os("SBC_MMC_TRACE").is_some();
        Card(card)
    }
    pub fn present(&self) -> bool {
        self.0.present()
    }
    fn command(&mut self, index: u32, arg: u32) -> Reply {
        self.0.command(index, arg)
    }
    fn in_range(&self, lba: u64, blocks: u64) -> bool {
        self.0.in_range(lba, blocks)
    }
    fn read_blocks(&mut self, lba: u64, out: &mut [u8]) {
        self.0.read_blocks(lba, out)
    }
    fn write_blocks(&mut self, lba: u64, data: &[u8]) {
        self.0.write_blocks(lba, data)
    }
    /// The backing disk.
    pub fn disk_mut(&mut self) -> Option<&mut Box<dyn Disk>> {
        self.0.disk.as_mut()
    }
}

/// The memory the IDMAC reaches: the DRAM, and the L2 LIM, where U-Boot SPL keeps its
/// descriptors and buffers.
pub struct DmaMem<'a> {
    pub dram: &'a mut FlatRam,
    pub sram: Option<&'a mut FlatRam>,
}

impl DmaMem<'_> {
    fn region(&mut self, addr: u64, n: usize) -> Option<&mut [u8]> {
        fn slice(r: &mut FlatRam, addr: u64, n: usize) -> Option<&mut [u8]> {
            let o = addr.checked_sub(r.base)? as usize;
            r.mem.get_mut(o..o.checked_add(n)?)
        }
        if let Some(sram) = self.sram.as_deref_mut() {
            if let Some(s) = slice(sram, addr, n) {
                return Some(s);
            }
        }
        slice(self.dram, addr, n)
    }
    fn read32(&mut self, addr: u64) -> Result<u32, ()> {
        self.region(addr, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or(())
    }
    fn write32(&mut self, addr: u64, v: u32) -> Result<(), ()> {
        self.region(addr, 4).map(|b| b.copy_from_slice(&v.to_le_bytes())).ok_or(())
    }
    fn load(&mut self, addr: u64, data: &[u8]) -> bool {
        self.region(addr, data.len()).map(|b| b.copy_from_slice(data)).is_some()
    }
}

/// A PIO write in progress: the FIFO collects `bytes` before they go to the card.
#[derive(Default)]
struct PioWrite {
    lba: Option<u64>,
    bytes: usize,
    data: Vec<u8>,
}

pub struct DwMmc {
    /// Physical base address and PLIC source, for the machine.
    pub base: u64,
    pub irq: usize,
    /// FIFO depth in 32-bit words (`fifo-depth`)
    fifo_depth: usize,
    pub card: Card,
    /// an SDIO card in the slot (instead of `card`)
    pub sdio: Option<Box<dyn SdioCard>>,
    sdio_rca: u16,
    sdio_selected: bool,
    /// the function, address and increment of a CMD53 write waiting for its data
    sdio_target: Option<(u8, u32, bool)>,
    /// `SBC_MMC_TRACE`: print SDIO commands
    trace: bool,
    regs: [u32; 0x40],
    rintsts: u32,
    idsts: u32,
    fifo: VecDeque<u32>,
    pio_write: Option<PioWrite>,
}

impl DwMmc {
    pub fn new(base: u64, irq: usize, fifo_depth: usize) -> Self {
        let mut regs = [0u32; 0x40];
        regs[FIFOTH / 4] = ((fifo_depth as u32) - 1) << 16;
        regs[0x14 / 4] = 0xffff_ff40; // TMOUT
        DwMmc {
            base,
            irq,
            fifo_depth,
            card: Card::new(None),
            sdio: None,
            sdio_rca: 0,
            sdio_selected: false,
            sdio_target: None,
            trace: std::env::var_os("SBC_MMC_TRACE").is_some(),
            regs,
            rintsts: 0,
            idsts: 0,
            fifo: VecDeque::new(),
            pio_write: None,
        }
    }

    /// Insert a card backed by `disk` (or empty the slot).
    pub fn insert(&mut self, disk: Option<Box<dyn Disk>>) {
        self.card = Card::new(disk);
    }

    pub fn contains(&self, addr: u64) -> bool {
        addr.wrapping_sub(self.base) < SIZE
    }

    /// RINTSTS with the SDIO card's interrupt (bit 16) while it asserts DAT[1].
    fn rint(&self) -> u32 {
        self.rintsts | if self.sdio.as_ref().is_some_and(|c| c.irq()) { INT_SDIO } else { 0 }
    }

    pub fn irq_level(&self) -> bool {
        self.regs[CTRL / 4] & CTRL_INT_ENABLE != 0 && self.rint() & self.regs[INTMASK / 4] != 0
            || self.idsts & self.regs[IDINTEN / 4] & 0x337 != 0
    }

    fn status(&self) -> u32 {
        // the model queues a whole PIO read at once; the hardware's FIFO holds at most
        // `fifo_depth` words, and STATUS's 13-bit count must not overflow (U-Boot reads that
        // many words, then looks again)
        let count = self.fifo.len().min(self.fifo_depth) as u32;
        let mut status = count << 17;
        if count == 0 {
            status |= 1 << 2; // FIFO empty
        }
        if count as usize >= self.fifo_depth {
            status |= 1 << 3; // FIFO full
        }
        if self.card.present() || self.sdio.is_some() {
            status |= 1 << 8; // DAT3: card present
        }
        status
    }

    pub fn read(&mut self, offset: u64) -> u32 {
        let v = self.read_reg(offset);
        if self.trace && std::env::var_os("SBC_MMC_REGS").is_some() && (offset as usize) < 0x100 {
            eprintln!("[dwmmc] read {offset:#x} = {v:#x}");
        }
        v
    }

    fn read_reg(&mut self, offset: u64) -> u32 {
        let offset = offset as usize;
        match offset {
            MINTSTS => self.rint() & self.regs[INTMASK / 4],
            RINTSTS => self.rint(),
            STATUS => self.status(),
            CDETECT => u32::from(!self.card.present() && self.sdio.is_none()),
            WRTPRT => 0,
            VERID => VERSION,
            HCON => HCONFIG,
            IDSTS => self.idsts,
            DATA.. => self.fifo.pop_front().unwrap_or(0),
            _ if offset < 0x100 => self.regs[offset / 4],
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u64, value: u32, ram: &mut FlatRam) {
        self.write_dma(offset, value, &mut DmaMem { dram: ram, sram: None });
    }

    /// A register write, with the IDMAC reaching `ram` (DRAM and, on the JH7110, the L2 LIM).
    pub fn write_dma(&mut self, offset: u64, value: u32, ram: &mut DmaMem) {
        let offset = offset as usize;
        if self.trace && std::env::var_os("SBC_MMC_REGS").is_some() && offset < 0x100 {
            eprintln!("[dwmmc] write {offset:#x} = {value:#x}");
        }
        match offset {
            CTRL => {
                // Resets complete at once.
                if value & CTRL_RESET != 0 {
                    self.rintsts = 0;
                    self.pio_write = None;
                }
                if value & (CTRL_RESET | CTRL_FIFO_RESET) != 0 {
                    self.fifo.clear();
                }
                self.regs[CTRL / 4] = value & !(CTRL_RESET | CTRL_FIFO_RESET | CTRL_DMA_RESET);
            }
            RINTSTS => self.rintsts &= !value,
            IDSTS => self.idsts &= !(value & 0x3ff),
            BMOD => self.regs[BMOD / 4] = value & !BMOD_SWRESET,
            CMD => {
                self.regs[CMD / 4] = value & !CMD_START;
                if value & CMD_START != 0 && value & CMD_UPD_CLK == 0 {
                    self.command(value, ram);
                }
            }
            MINTSTS | STATUS | CDETECT | WRTPRT | TCBCNT | TBBCNT | VERID | HCON | DSCADDR | BUFADDR => {}
            DATA.. => self.fifo_write(value),
            _ if offset < 0x100 => self.regs[offset / 4] = value,
            _ => {}
        }
    }

    fn uses_idmac(&self) -> bool {
        self.regs[CTRL / 4] & CTRL_USE_IDMAC != 0 && self.regs[BMOD / 4] & BMOD_ENABLE != 0
    }

    fn command(&mut self, cmd: u32, ram: &mut DmaMem) {
        if self.sdio.is_some() {
            return self.sdio_command(cmd, ram);
        }
        let index = cmd & 0x3f;
        let arg = self.regs[CMDARG / 4];
        let reply = self.card.command(index, arg);
        match reply.response {
            None if cmd & CMD_RESP_EXP != 0 => {
                self.rintsts |= INT_RTO | INT_CMD_DONE;
                return;
            }
            None => {}
            Some(Response::Short(word)) => self.regs[RESP0 / 4] = word,
            Some(Response::Long(value)) => {
                for i in 0..4 {
                    self.regs[RESP0 / 4 + i] = (value >> (32 * i)) as u32;
                }
            }
        }
        self.rintsts |= INT_CMD_DONE;
        if cmd & CMD_DAT_EXP == 0 {
            return;
        }
        let bytes = self.regs[BYTCNT / 4] as usize;
        let write = cmd & CMD_DAT_WR != 0;
        if self.trace {
            eprintln!("[dwmmc] CMD{index} data: {bytes} bytes, BLKSIZ {}, idmac {}, CTRL {:#x}, cmd {cmd:#x}", self.regs[BLKSIZ / 4], self.uses_idmac(), self.regs[CTRL / 4]);
        }
        let max_blocks = if self.uses_idmac() { MAX_BLOCK_DMA } else { MAX_TRANSFER };
        let ok = bytes <= max_blocks
            && match reply.data {
                Data::Bytes(mut data) if !write && bytes <= MAX_TRANSFER => {
                    data.resize(bytes, 0);
                    self.to_host(&data, ram)
                }
                Data::Read { lba } if !write && bytes.is_multiple_of(512) && self.card.in_range(lba, (bytes / 512) as u64) => {
                    let mut data = vec![0; bytes];
                    self.card.read_blocks(lba, &mut data);
                    self.to_host(&data, ram)
                }
                Data::Write { lba } if write && bytes.is_multiple_of(512) && self.card.in_range(lba, (bytes / 512) as u64) => {
                    self.from_host(Some(lba), bytes, ram)
                }
                _ => false,
            };
        if !ok {
            if self.trace {
                eprintln!("[dwmmc] data command {index} failed: {bytes} bytes, BLKSIZ {}, idmac {}, DBADDR {:#x}", self.regs[BLKSIZ / 4], self.uses_idmac(), self.regs[DBADDR / 4]);
            }
            self.regs[RESP0 / 4] |= OUT_OF_RANGE;
            self.rintsts |= INT_DRTO | if write { INT_EBE } else { 0 };
            if self.uses_idmac() {
                self.idsts |= IDMAC_AI | IDMAC_FBE;
            }
            return;
        }
        if cmd & CMD_SEND_STOP != 0 && self.pio_write.is_none() {
            self.auto_stop();
        }
    }

    /// The SDIO card's commands (SDIO Simplified Specification 3.0): identification,
    /// CMD52 register access and CMD53 block/byte transfers of BYTCNT bytes.
    fn sdio_command(&mut self, cmd: u32, ram: &mut DmaMem) {
        let index = cmd & 0x3f;
        let arg = self.regs[CMDARG / 4];
        let selected = self.sdio_selected;
        let r5 = |d: u8| -> u32 { ((if selected { 0x20 } else { 0x10 }) << 8) | d as u32 };
        let trace = self.trace;
        let Some(card) = self.sdio.as_mut() else { return };
        if trace {
            eprintln!("[sdio] CMD{index} arg {arg:#010x} cmd {cmd:#010x} bytcnt {}", self.regs[BYTCNT / 4]);
        }
        let resp = match index {
            0 => {
                self.sdio_selected = false;
                self.rintsts |= INT_CMD_DONE;
                return;
            }
            // R4: ready, the I/O functions, no memory, 2.7-3.6 V
            5 => (1 << 31) | ((card.num_functions() as u32 & 7) << 28) | 0x00ff_8000,
            3 => {
                self.sdio_rca = 1;
                1 << 16
            }
            7 => {
                self.sdio_selected = (arg >> 16) as u16 == self.sdio_rca;
                0x0000_0700
            }
            52 => {
                let (write, func, raw, addr) = (arg >> 31 != 0, ((arg >> 28) & 7) as u8, arg & (1 << 27) != 0, (arg >> 9) & 0x1_ffff);
                let d = card.rw_direct(write, func, addr, arg as u8, raw);
                r5(d)
            }
            53 => r5(0),
            _ => {
                self.rintsts |= INT_RTO | INT_CMD_DONE;
                return;
            }
        };
        self.regs[RESP0 / 4] = resp;
        self.rintsts |= INT_CMD_DONE;
        if index != 53 || cmd & CMD_DAT_EXP == 0 {
            return;
        }
        let (write, func, incr, addr) = (arg >> 31 != 0, ((arg >> 28) & 7) as u8, arg & (1 << 26) != 0, (arg >> 9) & 0x1_ffff);
        let bytes = (self.regs[BYTCNT / 4] as usize).max(self.regs[BLKSIZ / 4] as usize & 0xffff).min(MAX_TRANSFER);
        let ok = if write {
            self.sdio_target = Some((func, addr, incr));
            self.from_host(None, bytes, ram)
        } else {
            let mut data = vec![0u8; bytes];
            if let Some(c) = self.sdio.as_mut() {
                c.read_ext(func, addr, incr, &mut data);
            }
            self.to_host(&data, ram)
        };
        if !ok {
            self.sdio_target = None;
            self.rintsts |= INT_DRTO;
            if self.uses_idmac() {
                self.idsts |= IDMAC_AI | IDMAC_FBE;
            }
        }
    }

    /// Time passes for the SDIO card (firmware timers, delayed events).
    pub fn tick(&mut self, now: u64) {
        if let Some(c) = self.sdio.as_mut() {
            c.tick(now);
        }
    }

    /// When the SDIO card next acts on its own (ns; `u64::MAX` for never).
    pub fn next_event(&self) -> u64 {
        self.sdio.as_ref().and_then(|c| c.next_event()).unwrap_or(u64::MAX)
    }

    /// CMD12 sent by the controller after the data (SEND_STOP).
    fn auto_stop(&mut self) {
        if let Some(Response::Short(word)) = self.card.command(12, 0).response {
            self.regs[RESP0 / 4 + 1] = word;
        }
        self.rintsts |= INT_ACD;
    }

    /// Card -> host: through the IDMAC, or into the FIFO for PIO.
    #[allow(clippy::wrong_self_convention)]
    fn to_host(&mut self, data: &[u8], ram: &mut DmaMem) -> bool {
        if self.uses_idmac() {
            let mut pos = 0;
            let ok = self.walk(data.len(), ram, |ram, address, n| {
                let ok = ram.load(address, &data[pos..pos + n]);
                pos += n;
                ok
            });
            if ok {
                self.idsts |= IDMAC_RI | IDMAC_NI;
                self.rintsts |= INT_DATA_OVER;
            }
            return ok;
        }
        if data.len() > MAX_TRANSFER {
            return false;
        }
        self.fifo.clear();
        for chunk in data.chunks(4) {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.fifo.push_back(u32::from_le_bytes(word));
        }
        self.regs[TCBCNT / 4] = data.len() as u32;
        self.rintsts |= INT_RXDR | INT_DATA_OVER;
        true
    }

    /// Host -> card: through the IDMAC at once, or collected from the FIFO (PIO).
    #[allow(clippy::wrong_self_convention)]
    fn from_host(&mut self, lba: Option<u64>, bytes: usize, ram: &mut DmaMem) -> bool {
        if !self.uses_idmac() {
            self.pio_write = Some(PioWrite { lba, bytes, data: Vec::with_capacity(bytes) });
            self.rintsts |= INT_TXDR;
            return true;
        }
        let mut data = Vec::with_capacity(bytes);
        let ok = self.walk(bytes, ram, |ram, address, n| {
            match ram.region(address, n) {
                Some(b) => {
                    data.extend_from_slice(b);
                    true
                }
                None => false,
            }
        });
        if !ok {
            return false;
        }
        if let Some((func, addr, incr)) = self.sdio_target.take() {
            if let Some(c) = self.sdio.as_mut() {
                c.write_ext(func, addr, incr, &data);
            }
        } else if let Some(lba) = lba {
            self.card.write_blocks(lba, &data);
        }
        self.idsts |= IDMAC_TI | IDMAC_NI;
        self.rintsts |= INT_DATA_OVER;
        true
    }

    fn fifo_write(&mut self, value: u32) {
        let Some(pio) = self.pio_write.as_mut() else { return };
        pio.data.extend_from_slice(&value.to_le_bytes());
        if pio.data.len() >= pio.bytes {
            let pio = self.pio_write.take().expect("PIO write");
            if let Some((func, addr, incr)) = self.sdio_target.take() {
                if let Some(c) = self.sdio.as_mut() {
                    c.write_ext(func, addr, incr, &pio.data[..pio.bytes]);
                }
            } else if let Some(lba) = pio.lba {
                self.card.write_blocks(lba, &pio.data[..pio.bytes]);
            }
            self.regs[TCBCNT / 4] = pio.bytes as u32;
            self.rintsts |= INT_DATA_OVER;
            if self.regs[CMD / 4] & CMD_SEND_STOP != 0 {
                self.auto_stop();
            }
        }
    }

    /// Walk the IDMAC descriptor list from DBADDR, calling `chunk(buffer address, length)`
    /// for each owned buffer until `bytes` are covered; descriptors are handed back to the
    /// host (OWN cleared). Chained (CH) descriptors follow DES3; ring descriptors follow
    /// each other, back to DBADDR after the one marked end-of-ring (ER).
    fn walk(&mut self, mut bytes: usize, ram: &mut DmaMem, mut chunk: impl FnMut(&mut DmaMem, u64, usize) -> bool) -> bool {
        let base = self.regs[DBADDR / 4] as u64;
        let mut desc = base;
        // Every descriptor with a buffer brings `bytes` closer to 0; a run of descriptors
        // without one (a ring of empty descriptors) ends the walk.
        let mut empty = 0;
        loop {
            if bytes == 0 {
                self.regs[TCBCNT / 4] = self.regs[BYTCNT / 4];
                return true;
            }
            let Ok(des0) = ram.read32(desc) else { return false };
            if des0 & DES0_OWN == 0 {
                self.idsts |= IDMAC_DU | IDMAC_AI;
                return false;
            }
            let Ok(des1) = ram.read32(desc + 4) else { return false };
            let (Ok(buffer1), Ok(des3)) = (ram.read32(desc + 8), ram.read32(desc + 12)) else {
                return false;
            };
            // Buffer 1 (bits 12:0); in ring mode buffer 2 (bits 25:13) at DES3.
            let mut buffers = vec![(buffer1 as u64, (des1 & 0x1fff) as usize)];
            if des0 & DES0_CH == 0 {
                buffers.push((des3 as u64, ((des1 >> 13) & 0x1fff) as usize));
            }
            let before = bytes;
            for (address, size) in buffers {
                let n = size.min(bytes);
                if n > 0 {
                    if !chunk(ram, address, n) {
                        if self.trace {
                            eprintln!("[dwmmc] IDMAC buffer {address:#x}+{n:#x} (descriptor {desc:#x}) is outside RAM");
                        }
                        return false;
                    }
                    bytes -= n;
                }
            }
            empty = if bytes == before { empty + 1 } else { 0 };
            if empty > 4096 {
                return false;
            }
            let _ = ram.write32(desc, des0 & !DES0_OWN);
            self.regs[DSCADDR / 4] = desc as u32;
            if des0 & DES0_LD != 0 {
                if bytes == 0 {
                    self.regs[TCBCNT / 4] = self.regs[BYTCNT / 4];
                }
                return bytes == 0;
            }
            desc = if des0 & DES0_CH != 0 {
                des3 as u64
            } else if des0 & DES0_ER != 0 {
                base
            } else {
                desc + 16
            };
        }
    }
}

// Snapshots. Where the controller is and its FIFO's depth are the board's.
impl emu_core::snap::Snap for Card {
    fn save(&self, w: &mut emu_core::snap::W) { self.0.save(w) }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> { self.0.load(r) }
}

impl emu_core::snap::Snap for Box<dyn SdioCard> {
    fn save(&self, w: &mut emu_core::snap::W) { self.save_state(w) }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> { self.load_state(r) }
}

emu_core::snap_struct!(PioWrite { lba, bytes, data });
emu_core::snap_struct!(DwMmc { card, sdio_rca, sdio_selected, sdio_target, regs, rintsts, idsts, fifo, pio_write }
    fitted { sdio: "the Wi-Fi module" } skip { base, irq, fifo_depth, trace }
    after |m| {
        // a CMD53's function is 3 bits and its address 17
        if m.sdio_target.is_some_and(|(func, addr, _)| func > 7 || addr > 0x1_ffff) {
            return Err(emu_core::snap::SnapError("an SDIO write to a function or address CMD53 cannot name".into()));
        }
        Ok(())
    });

#[cfg(test)]
mod tests {
    use super::*;
    use emu_core::disk::MemDisk;
    use emu_core::Bus;

    const RAM: u64 = 0;

    fn setup() -> (DwMmc, FlatRam) {
        let mut mmc = DwMmc::new(0x1602_0000, 75, 32);
        let mut disk = MemDisk::new(2048);
        disk.0[512..516].copy_from_slice(b"SECT");
        mmc.insert(Some(Box::new(disk)));
        let mut ram = FlatRam::new(RAM, 0x10000);
        mmc.write(INTMASK as u64, 0xffff, &mut ram);
        mmc.write(CTRL as u64, CTRL_INT_ENABLE | CTRL_USE_IDMAC, &mut ram);
        mmc.write(BMOD as u64, BMOD_ENABLE, &mut ram);
        mmc.write(IDINTEN as u64, IDMAC_NI | IDMAC_RI | IDMAC_TI, &mut ram);
        (mmc, ram)
    }

    #[test]
    fn registers_above_the_array_read_as_zero() {
        // CDTHRCTL (0x100), UHS_REG_EXT (0x108) and the rest of 0x100..0x200 must not panic.
        let (mut mmc, _) = setup();
        for offset in (0x100..0x200).step_by(4) {
            assert_eq!(mmc.read(offset), 0);
        }
    }

    fn issue(mmc: &mut DwMmc, ram: &mut FlatRam, cmd: u32, arg: u32) {
        mmc.write(CMDARG as u64, arg, ram);
        mmc.write(CMD as u64, CMD_START | CMD_RESP_EXP | cmd, ram);
    }

    fn init_sd(mmc: &mut DwMmc, ram: &mut FlatRam) {
        for (cmd, arg) in [(0, 0), (8, 0x1aa), (55, 0), (41, 0x40ff_8000), (2, 0), (3, 0), (7, 0x5bc0 << 16)] {
            issue(mmc, ram, cmd, arg);
        }
    }

    /// Two chained descriptors of 512 bytes at 0x100, buffers at 0x1000 and 0x1200.
    fn descriptors(ram: &mut FlatRam) {
        for (i, (buffer, last)) in [(0x1000u32, false), (0x1200, true)].into_iter().enumerate() {
            let d = RAM + 0x100 + i as u64 * 16;
            ram.write32(d, DES0_OWN | DES0_CH | if last { DES0_LD } else { 0 }).unwrap();
            ram.write32(d + 4, 512).unwrap();
            ram.write32(d + 8, buffer).unwrap();
            ram.write32(d + 12, (d + 16) as u32).unwrap();
        }
    }

    #[test]
    fn idmac_multi_block_read_and_write() {
        let (mut mmc, mut ram) = setup();
        init_sd(&mut mmc, &mut ram);
        descriptors(&mut ram);
        mmc.write(DBADDR as u64, 0x100, &mut ram);
        mmc.write(BYTCNT as u64, 1024, &mut ram);
        mmc.write(RINTSTS as u64, u32::MAX, &mut ram);
        issue(&mut mmc, &mut ram, 18 | CMD_DAT_EXP, 1);
        assert_eq!(&ram.mem[0x1000..0x1004], b"SECT");
        assert_eq!(mmc.read(RINTSTS as u64) & (INT_CMD_DONE | INT_DATA_OVER), INT_CMD_DONE | INT_DATA_OVER);
        assert_ne!(mmc.read(IDSTS as u64) & IDMAC_RI, 0);
        assert_eq!(ram.read32(0x100).unwrap() & DES0_OWN, 0, "descriptor returned");
        assert!(mmc.irq_level());
        assert_eq!(mmc.read(CMD as u64) & CMD_START, 0);
        // Write back two blocks at 10.
        descriptors(&mut ram);
        ram.mem[0x1200..0x1204].copy_from_slice(b"WRIT");
        issue(&mut mmc, &mut ram, 25 | CMD_DAT_EXP | CMD_DAT_WR, 10);
        let card = &mut mmc.card;
        let mut out = [0u8; 512];
        card.read_blocks(11, &mut out);
        assert_eq!(&out[..4], b"WRIT");
    }

    /// StarFive's U-Boot reads an 18.7 MB initrd with one CMD18: 36536 blocks through 4567
    /// chained descriptors of 4 KiB (more than the 16 MiB and 4096 descriptors once accepted).
    /// Small buffers (256 bytes: 73072 descriptors) work as well as large ones.
    #[test]
    fn a_u_boot_sized_read_through_4567_descriptors() {
        const BLOCKS: usize = 36536;
        for chunk in [4096usize, 256] {
            let mut mmc = DwMmc::new(0x1602_0000, 75, 32);
            // (a card's capacity is a whole number of its size units: 20 MiB)
            let mut disk = MemDisk::new(40960);
            let last = (BLOCKS - 1) * 512;
            disk.0[last..last + 4].copy_from_slice(b"LAST");
            mmc.insert(Some(Box::new(disk)));
            let n = (BLOCKS * 512).div_ceil(chunk);
            let (descs, data) = (0x10_0000u64, 0x10_0000 + n as u64 * 16);
            let mut ram = FlatRam::new(RAM, data as usize + BLOCKS * 512);
            mmc.write(INTMASK as u64, 0xffff, &mut ram);
            mmc.write(CTRL as u64, CTRL_USE_IDMAC, &mut ram);
            mmc.write(BMOD as u64, BMOD_ENABLE, &mut ram);
            init_sd(&mut mmc, &mut ram);
            for i in 0..n {
                let d = descs + i as u64 * 16;
                ram.write32(d, DES0_OWN | DES0_CH | if i == n - 1 { DES0_LD } else { 0 }).unwrap();
                ram.write32(d + 4, chunk as u32).unwrap();
                ram.write32(d + 8, (data + (i * chunk) as u64) as u32).unwrap();
                ram.write32(d + 12, (d + 16) as u32).unwrap();
            }
            mmc.write(DBADDR as u64, descs as u32, &mut ram);
            mmc.write(BYTCNT as u64, (BLOCKS * 512) as u32, &mut ram);
            mmc.write(RINTSTS as u64, u32::MAX, &mut ram);
            issue(&mut mmc, &mut ram, 18 | CMD_DAT_EXP, 0);
            assert_ne!(mmc.read(RINTSTS as u64) & INT_DATA_OVER, 0, "{chunk}-byte descriptors: the read completes");
            assert_eq!(&ram.mem[data as usize + last..data as usize + last + 4], b"LAST");
            assert_eq!(ram.read32(descs + (n as u64 - 1) * 16).unwrap() & DES0_OWN, 0);
        }
    }

    /// A ring of descriptors without buffers ends the walk instead of spinning.
    #[test]
    fn a_ring_of_empty_descriptors_ends_the_transfer() {
        let (mut mmc, mut ram) = setup();
        init_sd(&mut mmc, &mut ram);
        ram.write32(0x100, DES0_OWN | DES0_ER).unwrap();
        ram.write32(0x104, 0).unwrap();
        mmc.write(DBADDR as u64, 0x100, &mut ram);
        mmc.write(BYTCNT as u64, 512, &mut ram);
        mmc.write(RINTSTS as u64, u32::MAX, &mut ram);
        issue(&mut mmc, &mut ram, 17 | CMD_DAT_EXP, 0);
        assert_eq!(mmc.read(RINTSTS as u64) & INT_DATA_OVER, 0);
        assert_ne!(mmc.read(RINTSTS as u64) & INT_DRTO, 0);
    }

    #[test]
    fn pio_read_of_the_scr_and_response_timeouts() {
        let (mut mmc, mut ram) = setup();
        init_sd(&mut mmc, &mut ram);
        mmc.write(CTRL as u64, CTRL_INT_ENABLE, &mut ram); // no IDMAC
        mmc.write(BYTCNT as u64, 8, &mut ram);
        issue(&mut mmc, &mut ram, 55, 0x5bc0 << 16);
        issue(&mut mmc, &mut ram, 51 | CMD_DAT_EXP, 0);
        assert_eq!(mmc.read(STATUS as u64) >> 17 & 0x1fff, 2);
        assert_eq!(mmc.read(DATA as u64), 0x0080_3502);
        assert_ne!(mmc.read(RINTSTS as u64) & INT_DATA_OVER, 0);
        mmc.write(RINTSTS as u64, u32::MAX, &mut ram);
        issue(&mut mmc, &mut ram, 5, 0); // SDIO probe: no answer
        assert_eq!(mmc.read(RINTSTS as u64) & (INT_RTO | INT_CMD_DONE), INT_RTO | INT_CMD_DONE);
        mmc.insert(None);
        assert_eq!(mmc.read(CDETECT as u64) & 1, 1, "no card");
    }

    /// An SDIO write to a function or address no CMD53 names is refused on restore (the
    /// address arithmetic would overflow when its data arrives).
    #[test]
    fn a_snapshot_with_an_impossible_sdio_target_is_refused() {
        let mut m = crate::Machine::new(8 << 20);
        m.soc.sdio0.sdio_target = Some((1, 0x1_ffff, true));
        crate::Machine::new(8 << 20).restore(&m.save().unwrap()).unwrap();
        assert!(crate::machine::refused(|m| m.soc.sdio0.sdio_target = Some((0, u32::MAX, true))).contains("SDIO"));
        assert!(crate::machine::refused(|m| m.soc.sdio0.sdio_target = Some((8, 0, true))).contains("SDIO"));
    }
}
