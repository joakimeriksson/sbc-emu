//! ST's ST25R100 NFC reader (datasheet DS14139) as an SPI device, the way Pollen's `nfcd` drives
//! the one on the Microduck beta board (`/dev/spidev1.0`; its userspace driver is
//! `nfc/src/st25r100.rs`, which polls the IRQ status registers and never looks at the IRQ or
//! RESET pins). What is modelled, in the order the driver meets it:
//!
//! - **SPI framing** (§5.8.2, mode 1, one transaction per chip select): a first byte `0x80 | a`
//!   reads registers from `a` on, auto-incremented, `a` below 0x40 writes them the same way,
//!   `0x5F` loads the FIFO and `0xDF` reads it, `0x60`-`0x7F` are direct commands. What the chip
//!   shifts out during the first byte is 0;
//! - **registers**: 64 that read back what was written, except the read-only ones: display 1-3
//!   (`osc_ok` in display 1 once the oscillator has run 600 µs), FIFO status 1-2, the collision
//!   display, IRQ status 1-3 and the IC identity, 0xA9 (an ST25R100, revision 1.1: what the
//!   board's chip answered). Power-on values are the ones the driver documents (correlators,
//!   protocol, Rx and Tx analog); the rest power on as 0;
//! - **interrupts**: IRQ status 1-3 (0x3C-0x3E) latch, and each clears when read. The bits set
//!   are the ones the driver tests: `I_rxs` and `I_rxe` (status 1), `I_nre` and `I_crc` (status
//!   2), `I_dct` (status 3). [`SpiDevice::irq`] is the IRQ pin, active high: a latched bit its
//!   mask (0x39-0x3B, the three registers before the status ones; 0 enables) lets through;
//! - **direct commands**: Set Default (power-on registers, FIFO cleared, field off), Stop All
//!   (the exchange cancelled, FIFO cleared), Adjust Regulators (`I_dct` 2 ms later), Transmit
//!   Data; Clear RX Gain and every other code are accepted and change nothing;
//! - **the field**: on while the operation register has `en` and `tx_en`, on the RFO/RFI pair
//!   the General register picks (`single` and `rfo2`; `single` clear drives both). A tag is
//!   powered only by the pair it lies on, and forgets its state when the field leaves it — which
//!   is what the driver's field reset before every WUPA relies on;
//! - **an exchange**: Transmit Data sends the TX frame registers' `ntx` bytes and `nbtx` bits from
//!   the FIFO, with CRC_A appended when Protocol TX 1 asks; the frame's air time is counted at
//!   106 kbit/s (ISO 15693's 1-of-4 at 26.48 kbit/s when the protocol is that), the tag answers
//!   1172/fc after it, and `I_rxs` and `I_rxe` follow the answer's own air time. The received bytes
//!   go to the 256-byte FIFO with their CRC left in, as the board's chip does; with Protocol RX 1's
//!   CRC check on, a bad or missing CRC adds `I_crc`. Without an answer, the no-response timer
//!   (NRT 1-2 in 64/fc steps, or 4096/fc with `nrt_step`) fires `I_nre` from the end of the frame;
//!   an answer that would start after it is lost. So with no tag every request — ISO 14443A,
//!   ISO 15693, anything else — ends in `I_nre` after exactly the timeout asked for;
//! - **a tag** ([`St25r100::present`], [`Tag`]): an ISO 14443-3A NFC Forum Type 2 tag, an NTAG215
//!   (ATQA 0044, SAK 00, a 7-byte UID over two cascade levels; 4- and 10-byte UIDs cascade too):
//!   REQA/WUPA, anticollision (NVB 0x20 and byte-aligned partial UIDs) and SELECT, READ (with
//!   the NTAG's roll-over), FAST_READ, WRITE (ACK 4.1 ms later; pages 2, 3 and 130 OR in as OTP and
//!   lock bits do), GET_VERSION, READ_SIG (zeros) and HLTA, with the ISO 14443-3 state machine
//!   (IDLE, READY, ACTIVE, HALT) and NAKs as an NTAG21x sends them. Its NDEF is a TLV in the user
//!   memory from page 4, after a capability container of E1 10 3E 00.
//!
//! Not modelled: the RF front end (regulators, Tx driver resistance, modulation, Rx gain,
//! correlators and filters are registers that only read back), the general-purpose and wake-up
//! timers, EMD suppression and `nrt_emd`, FIFO water-level interrupts (a FIFO overflow keeps the
//! first 256 bytes and says nothing — so a FAST_READ of more than 63 pages comes back short, as
//! it would from a FIFO that size), `I_txe` and the other IRQ bits, the collision display,
//! parity errors, bit collisions (one tag at a time), bit-oriented anticollision frames, card
//! emulation, and tags of any other technology: ISO 14443B, FeliCa and ISO 15693 requests are
//! sent and timed, and nothing answers them. A tag's lock bits are kept, not enforced, and it has
//! no password protection.
//!
//! The RESET pin is active high (§5.1; the beta board's device tree holds it low with a GPIO hog):
//! [`St25r100::set_reset`] high holds the chip at its power-on state with the SPI ignored.
use crate::spi::SpiDevice;
use std::collections::VecDeque;

// Registers (DS14139 §5.13, the addresses of Pollen's driver; the IRQ masks are the three before
// the IRQ status registers)
const OPERATION: usize = 0x00;
const GENERAL: usize = 0x01;
const TX_DRIVER: usize = 0x03;
const TX_MOD: usize = 0x04;
const RX_ANA2: usize = 0x07;
const RX_DIG: usize = 0x08;
const CORR1: usize = 0x09;
const CORR4: usize = 0x0c;
const CORR5: usize = 0x0d;
const DISPLAY1: usize = 0x0f;
const DISPLAY3: usize = 0x11;
const PROTOCOL: usize = 0x12;
const PROTOCOL_TX1: usize = 0x13;
const PROTOCOL_RX1: usize = 0x16;
const NRT_GPT_CONFIG: usize = 0x1e;
const NRT1: usize = 0x1f;
const NRT2: usize = 0x20;
const TX_FRAME1: usize = 0x34;
const TX_FRAME2: usize = 0x35;
const FIFO_STATUS1: usize = 0x36;
const FIFO_STATUS2: usize = 0x37;
const COLLISION: usize = 0x38;
const IRQ_MASK1: usize = 0x39;
const IRQ_STATUS1: usize = 0x3c;
const IRQ_STATUS2: usize = 0x3d;
const IRQ_STATUS3: usize = 0x3e;
const IC_IDENTITY: usize = 0x3f;

/// Power-on values that are not 0: the ones Pollen's driver names (Tx modulation 15% with the AM
/// regulator off, Rx analog 2 at 2 dB, the Rx filter, correlators 1, 4 and 5, ISO 14443A framing).
/// Tx driver: `d_res` not 0 at power-on, the driver says, without its value; 2 is a placeholder.
const POWER_ON: [(usize, u8); 8] = [
    (TX_DRIVER, 0x02),
    (TX_MOD, 0x70),
    (RX_ANA2, 0x08),
    (RX_DIG, 0x4c),
    (CORR1, 0x91),
    (CORR4, 0xaa),
    (CORR5, 0x03),
    (PROTOCOL, 0x01),
];

/// `ic_type` 0b10101 in the top five bits, revision 1.1 below.
const IDENTITY: u8 = 0xa9;

const READ: u8 = 0x80;
const FIFO: u8 = 0x5f;
const FIFO_READ: u8 = READ | FIFO;
/// §5.6.
const FIFO_DEPTH: usize = 256;

const CMD_SET_DEFAULT: u8 = 0x60;
const CMD_STOP_ALL: u8 = 0x62;
const CMD_ADJUST_REGULATORS: u8 = 0x68;
const CMD_TRANSMIT_DATA: u8 = 0x6a;

const OP_TX_EN: u8 = 1 << 5;
const OP_RX_EN: u8 = 1 << 4;
const OP_EN: u8 = 1 << 1;
const GEN_SINGLE: u8 = 1 << 5;
const GEN_RFO2: u8 = 1 << 4;
const OSC_OK: u8 = 1 << 5;
const TX_CRC: u8 = 1 << 5;
const RX_CRC: u8 = 1 << 2;
const OM_MASK: u8 = 0x0f;
const OM_ISO14443A: u8 = 0x01;
const OM_ISO15693: u8 = 0x05;
const NRT_STEP_4096FC: u8 = 1 << 0;
/// FIFO status 2: bit 8 of the byte count.
const FIFO_COUNT_B8: u8 = 1 << 6;

// IRQ status 1, 2, 3
const I_RXE: u8 = 1 << 3;
const I_RXS: u8 = 1 << 2;
const I_NRE: u8 = 1 << 6;
const I_CRC: u8 = 1 << 3;
const I_DCT: u8 = 1 << 4;

/// From `en` to `osc_ok`.
const OSC_START_NS: u64 = 600_000;
/// Adjust Regulators, to `I_dct`.
const ADJUST_NS: u64 = 2_000_000;
/// A bit at 106 kbit/s, in carrier periods.
const BIT_FC: u64 = 128;
/// ISO 14443-3's frame delay time for an answer after a frame ending in 1 (n = 9).
const FDT_FC: u64 = 1172;
/// An NTAG21x's EEPROM write, before its ACK.
const WRITE_NS: u64 = 4_100_000;

/// Nanoseconds for `cycles` periods of the 13.56 MHz carrier.
fn fc(cycles: u64) -> u64 {
    cycles * 100_000 / 1_356
}

/// CRC_A (ISO 14443-3 Annex B): what follows a frame, low byte first.
pub fn crc_a(data: &[u8]) -> [u8; 2] {
    let mut crc: u16 = 0x6363;
    for &b in data {
        let mut ch = b ^ crc as u8;
        ch ^= ch << 4;
        let ch = ch as u16;
        crc = (crc >> 8) ^ (ch << 8) ^ (ch << 3) ^ (ch >> 4);
    }
    crc.to_le_bytes()
}

/// A frame that ends in its own correct CRC_A.
fn crc_ok(frame: &[u8]) -> bool {
    frame.len() >= 3 && crc_a(&frame[..frame.len() - 2]) == frame[frame.len() - 2..]
}

/// Air time of an ISO 14443A frame at 106 kbit/s: whole bytes with their parity, a last byte of
/// `bits`, start and end of frame.
fn air_ns(bytes: usize, bits: u8) -> u64 {
    let n = bytes as u64;
    let bits = if bits >= 8 || n == 0 { n * 9 } else { (n - 1) * 9 + bits as u64 };
    fc((bits + 2) * BIT_FC)
}

/// Which of the reader's RFO/RFI pairs a tag lies on. On the beta board RFO1 is the beak's
/// antenna and RFO2 the head's (`nfcd` polls RFO1 first).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Antenna {
    Rfo1,
    #[default]
    Rfo2,
    /// Close to both: answers whichever is driven.
    Either,
}
emu_core::snap_enum!(Antenna { Rfo1, Rfo2, Either });

/// ISO 14443-3 PICC states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// No field.
    #[default]
    Off,
    Idle,
    /// Woken, selecting the cascade level `level`.
    Ready,
    Active,
    Halt,
}
emu_core::snap_enum!(State { Off, Idle, Ready, Active, Halt });

const REQA: u8 = 0x26;
const WUPA: u8 = 0x52;
const SEL: [u8; 3] = [0x93, 0x95, 0x97];
const CASCADE_TAG: u8 = 0x88;
const NVB_SELECT: u8 = 0x70;
/// SAK of a level whose UID continues.
const SAK_MORE: u8 = 0x04;
const T2_READ: u8 = 0x30;
const T2_FAST_READ: u8 = 0x3a;
const T2_WRITE: u8 = 0xa2;
const T2_GET_VERSION: u8 = 0x60;
const T2_READ_SIG: u8 = 0x3c;
const HLTA: u8 = 0x50;
const ACK: u8 = 0x0a;
const NAK_ARGUMENT: u8 = 0x00;
const NAK_CRC: u8 = 0x01;

/// NTAG215: 135 pages; the user memory is pages 4-129, 504 bytes, of which the capability
/// container gives 496 (0x3E × 8) to NDEF.
const NTAG215_PAGES: usize = 135;
const NTAG215_CC: [u8; 4] = [0xe1, 0x10, 0x3e, 0x00];
const NTAG215_VERSION: [u8; 8] = [0x00, 0x04, 0x04, 0x02, 0x01, 0x00, 0x11, 0x03];
const PAGE_USER: usize = 4;
const NTAG215_DYN_LOCK: usize = 130;
/// PWD and PACK, which read as zeros.
const NTAG215_PWD: usize = 133;

/// An NFC Forum Type 2 tag on ISO 14443A.
#[derive(Clone, Debug, Default)]
pub struct Tag {
    uid: Vec<u8>,
    atqa: [u8; 2],
    sak: u8,
    pages: Vec<[u8; 4]>,
    version: [u8; 8],
    /// Where it lies.
    pub antenna: Antenna,
    state: State,
    level: u8,
    /// It was woken from HALT, so an error puts it back there rather than in IDLE.
    halted: bool,
}

/// What a tag sends back: its bytes as on air (CRC included), the bits of the last one, and how
/// long after the end of the reader's frame it starts.
struct Air {
    bytes: Vec<u8>,
    bits: u8,
    delay_ns: u64,
}

impl Air {
    fn bytes(bytes: Vec<u8>) -> Self {
        Air { bytes, bits: 8, delay_ns: fc(FDT_FC) }
    }
    fn with_crc(mut bytes: Vec<u8>) -> Self {
        let crc = crc_a(&bytes);
        bytes.extend(crc);
        Air::bytes(bytes)
    }
    fn nibble(n: u8) -> Self {
        Air { bytes: vec![n], bits: 4, delay_ns: fc(FDT_FC) }
    }
}

impl Tag {
    /// An NTAG215 with this UID (NXP's start with 0x04) whose user memory holds `message`, an NDEF
    /// message ([`text_record`] makes one), in an NDEF TLV with its terminator. Refused when it
    /// does not fit the 496 bytes the capability container gives NDEF.
    pub fn ntag215(uid: [u8; 7], message: &[u8]) -> Result<Tag, String> {
        let mut tlv = vec![0x03];
        if message.len() < 0xff {
            tlv.push(message.len() as u8);
        } else {
            tlv.push(0xff);
            tlv.extend((message.len() as u16).to_be_bytes());
        }
        tlv.extend(message);
        tlv.push(0xfe);
        let room = NTAG215_CC[2] as usize * 8;
        if tlv.len() > room {
            return Err(format!(
                "an NDEF message of {} bytes: an NTAG215 holds {room} bytes of TLV",
                message.len()
            ));
        }
        let mut pages = vec![[0u8; 4]; NTAG215_PAGES];
        let [u0, u1, u2, u3, u4, u5, u6] = uid;
        pages[0] = [u0, u1, u2, CASCADE_TAG ^ u0 ^ u1 ^ u2];
        pages[1] = [u3, u4, u5, u6];
        pages[2] = [u3 ^ u4 ^ u5 ^ u6, 0x48, 0x00, 0x00];
        pages[3] = NTAG215_CC;
        for (i, chunk) in tlv.chunks(4).enumerate() {
            pages[PAGE_USER + i][..chunk.len()].copy_from_slice(chunk);
        }
        pages[NTAG215_DYN_LOCK] = [0x00, 0x00, 0x00, 0xbd];
        pages[131] = [0x04, 0x00, 0x00, 0xff];
        pages[132] = [0x00, 0x05, 0x00, 0x00];
        Ok(Tag {
            uid: uid.to_vec(),
            atqa: [0x44, 0x00],
            sak: 0x00,
            pages,
            version: NTAG215_VERSION,
            antenna: Antenna::default(),
            state: State::Off,
            level: 0,
            halted: false,
        })
    }

    /// The same tag, lying on `antenna`.
    pub fn on(mut self, antenna: Antenna) -> Tag {
        self.antenna = antenna;
        self
    }

    pub fn uid(&self) -> &[u8] {
        &self.uid
    }

    /// Its memory, as a reader's WRITEs have left it.
    pub fn pages(&self) -> &[[u8; 4]] {
        &self.pages
    }

    /// The NDEF message in its user memory: the value of the first NDEF TLV from page 4, past
    /// NULL and other TLVs. `None` for a blank tag (a terminator first, or no NDEF TLV).
    pub fn ndef_message(&self) -> Option<Vec<u8>> {
        let mem: Vec<u8> = self.pages.get(PAGE_USER..)?.iter().flatten().copied().collect();
        let mut i = 0;
        while i < mem.len() {
            match mem[i] {
                0x00 => i += 1,
                0xfe => return None,
                t => {
                    let (len, start) = match mem.get(i + 1..i + 4)? {
                        [0xff, hi, lo] => (u16::from_be_bytes([*hi, *lo]) as usize, i + 4),
                        [len, ..] => (*len as usize, i + 2),
                        _ => return None,
                    };
                    if t == 0x03 {
                        return mem.get(start..start + len).map(<[u8]>::to_vec);
                    }
                    i = start + len;
                }
            }
        }
        None
    }

    fn levels(&self) -> u8 {
        match self.uid.len() {
            0..=4 => 1,
            5..=7 => 2,
            _ => 3,
        }
    }

    /// Cascade level `level`'s four UID bytes (a cascade tag first when more follow) and its BCC.
    fn level_bytes(&self, level: u8) -> [u8; 5] {
        let l = level as usize;
        let u = &self.uid;
        let four = if level < self.levels() {
            [CASCADE_TAG, u[3 * (l - 1)], u[3 * (l - 1) + 1], u[3 * (l - 1) + 2]]
        } else {
            let n = u.len();
            [u[n - 4], u[n - 3], u[n - 2], u[n - 1]]
        };
        [four[0], four[1], four[2], four[3], four[0] ^ four[1] ^ four[2] ^ four[3]]
    }

    /// The field reaching it (`on`) or not.
    fn power(&mut self, on: bool) {
        if !on {
            self.state = State::Off;
        } else if self.state == State::Off {
            self.state = State::Idle;
            self.halted = false;
            self.level = 0;
        }
    }

    /// An unexpected frame in READY or ACTIVE: back to IDLE, or HALT if it was woken from there.
    fn fall_back(&mut self) {
        if matches!(self.state, State::Ready | State::Active) {
            self.state = if self.halted { State::Halt } else { State::Idle };
        }
    }

    /// A frame from the reader: its bytes as on air and the bits of the last one.
    fn hear(&mut self, frame: &[u8], bits: u8) -> Option<Air> {
        if self.state == State::Off || frame.is_empty() {
            return None;
        }
        if frame.len() == 1 && bits == 7 {
            let wakes = match frame[0] {
                REQA => self.state == State::Idle,
                WUPA => matches!(self.state, State::Idle | State::Halt),
                _ => false,
            };
            if wakes {
                self.halted = self.state == State::Halt;
                self.state = State::Ready;
                self.level = 1;
                return Some(Air::bytes(self.atqa.to_vec()));
            }
            self.fall_back();
            return None;
        }
        if bits != 8 {
            self.fall_back();
            return None;
        }
        match self.state {
            State::Ready => self.anticollision(frame),
            State::Active => self.command(frame),
            _ => None,
        }
    }

    fn anticollision(&mut self, frame: &[u8]) -> Option<Air> {
        let sel = SEL[self.level as usize - 1];
        let mine = self.level_bytes(self.level);
        match frame {
            [s, NVB_SELECT, rest @ ..] if *s == sel && rest.len() == 7 => {
                if !crc_ok(frame) || rest[..5] != mine {
                    self.fall_back();
                    return None;
                }
                if self.level == self.levels() {
                    self.state = State::Active;
                    Some(Air::with_crc(vec![self.sak]))
                } else {
                    self.level += 1;
                    Some(Air::with_crc(vec![SAK_MORE]))
                }
            }
            // NVB: the frame's length in bytes, the UID bytes known included, in the high nibble
            [s, nvb, known @ ..] if *s == sel && nvb & 0x0f == 0 && (0x20..NVB_SELECT).contains(nvb) => {
                let k = (*nvb >> 4) as usize - 2;
                if known.len() != k {
                    self.fall_back();
                    return None;
                }
                // a UID that does not start with the bytes known stays quiet, and READY
                (known == &mine[..k]).then(|| Air::bytes(mine[k..].to_vec()))
            }
            _ => {
                self.fall_back();
                None
            }
        }
    }

    /// A command to the selected tag: always with a CRC.
    fn command(&mut self, frame: &[u8]) -> Option<Air> {
        if frame.len() < 3 {
            self.fall_back();
            return None;
        }
        if !crc_ok(frame) {
            self.fall_back();
            return Some(Air::nibble(NAK_CRC));
        }
        let n = self.pages.len();
        match frame[..frame.len() - 2] {
            [T2_READ, page] if (page as usize) < n => {
                let data = (0..4).flat_map(|i| self.page_out((page as usize + i) % n)).collect();
                Some(Air::with_crc(data))
            }
            [T2_FAST_READ, first, last] if first <= last && (last as usize) < n => {
                let data = (first as usize..=last as usize).flat_map(|p| self.page_out(p)).collect();
                Some(Air::with_crc(data))
            }
            [T2_WRITE, page, a, b, c, d] if (2..n).contains(&(page as usize)) => {
                let page = page as usize;
                let p = &mut self.pages[page];
                match page {
                    // the static lock bytes, after the UID's last check byte and the internal one
                    2 => {
                        p[2] |= c;
                        p[3] |= d;
                    }
                    // the capability container and the dynamic lock bits: one-time programmable
                    3 | NTAG215_DYN_LOCK => {
                        for (m, v) in p.iter_mut().zip([a, b, c, d]) {
                            *m |= v;
                        }
                    }
                    _ => *p = [a, b, c, d],
                }
                Some(Air { delay_ns: WRITE_NS, ..Air::nibble(ACK) })
            }
            [T2_GET_VERSION] => Some(Air::with_crc(self.version.to_vec())),
            [T2_READ_SIG, 0x00] => Some(Air::with_crc(vec![0; 32])),
            [HLTA, 0x00] => {
                self.state = State::Halt;
                None
            }
            // an address out of range, or a page that is not writable
            [T2_READ, ..] | [T2_FAST_READ, ..] | [T2_WRITE, ..] => {
                self.fall_back();
                Some(Air::nibble(NAK_ARGUMENT))
            }
            _ => {
                self.fall_back();
                None
            }
        }
    }

    /// A page as a READ gives it: PWD and PACK as zeros.
    fn page_out(&self, page: usize) -> [u8; 4] {
        if self.pages.len() == NTAG215_PAGES && page >= NTAG215_PWD {
            [0; 4]
        } else {
            self.pages[page]
        }
    }
}

emu_core::snap_struct!(Tag { uid, atqa, sak, pages, version, antenna, state, level, halted });

/// An NDEF message of one well-known Text record (`T`, UTF-8, language `en`): what a phone app
/// writes for a text, and what Pollen's pairing tags hold (`microduck_gamepad_pairing`).
pub fn text_record(text: &str) -> Vec<u8> {
    let mut payload = vec![2, b'e', b'n'];
    payload.extend(text.as_bytes());
    let mut record = Vec::with_capacity(payload.len() + 7);
    // MB, ME, TNF well known; SR when the payload's length fits a byte
    match u8::try_from(payload.len()) {
        Ok(len) => record.extend([0xd1, 1, len]),
        Err(_) => {
            record.extend([0xc1, 1]);
            record.extend((payload.len() as u32).to_be_bytes());
        }
    }
    record.push(b'T');
    record.extend(payload);
    record
}

/// An exchange under way, from Transmit Data to its last interrupt.
#[derive(Clone, Debug, Default)]
struct Exchange {
    /// The tag's answer, CRC included, and the bits of its last byte; `answered` false: none.
    reply: Vec<u8>,
    reply_bits: u8,
    answered: bool,
    rxs_ns: u64,
    rxe_ns: u64,
    started: bool,
    /// When the no-response timer fires; `None`: it is not running.
    nre_ns: Option<u64>,
    /// Protocol RX 1 asked for the received CRC_A to be checked.
    check_crc: bool,
}
emu_core::snap_struct!(Exchange { reply, reply_bits, answered, rxs_ns, rxe_ns, started, nre_ns, check_crc });

pub struct St25r100 {
    regs: [u8; 64],
    fifo: VecDeque<u8>,
    /// The first byte of the SPI transaction under way, and the register the next byte reaches.
    spi_op: Option<u8>,
    spi_at: u8,
    now_ns: u64,
    /// When `en` was set: the oscillator runs from then on.
    osc_since: Option<u64>,
    /// When Adjust Regulators ends.
    dct_ns: Option<u64>,
    exchange: Option<Exchange>,
    /// The RESET pin is high.
    reset: bool,
    tag: Option<Tag>,
    /// Frames sent (Transmit Data), for a board's statistics.
    pub transmits: u64,
}

emu_core::snap_struct!(St25r100 { regs, fifo, spi_op, spi_at, now_ns, osc_since, dct_ns, exchange, reset, tag, transmits });

impl Default for St25r100 {
    fn default() -> Self {
        Self::new()
    }
}

impl St25r100 {
    /// At power-on, out of reset, with no tag near.
    pub fn new() -> Self {
        let mut c = St25r100 {
            regs: [0; 64],
            fifo: VecDeque::new(),
            spi_op: None,
            spi_at: 0,
            now_ns: 0,
            osc_since: None,
            dct_ns: None,
            exchange: None,
            reset: false,
            tag: None,
            transmits: 0,
        };
        c.set_default();
        c
    }

    /// Put a tag near the reader (`Some`), or take it away (`None`). One at a time; a new one
    /// replaces the last. It is powered at once if the field reaches where it lies.
    pub fn present(&mut self, tag: Option<Tag>) {
        self.tag = tag.map(|mut t| {
            t.state = State::Off;
            t
        });
        self.update_field();
    }

    /// The tag near the reader, as the reader's writes have left it.
    pub fn tag(&self) -> Option<&Tag> {
        self.tag.as_ref()
    }

    /// The RESET pin (active high): high holds the chip in reset, at its power-on state, deaf
    /// to the SPI and with its IRQ pin low.
    pub fn set_reset(&mut self, high: bool) {
        if high {
            self.set_default();
        }
        self.reset = high;
    }

    /// Where the field is now: `None` off, `Either` on both pairs.
    pub fn field(&self) -> Option<Antenna> {
        if self.reset || self.regs[OPERATION] & (OP_EN | OP_TX_EN) != OP_EN | OP_TX_EN {
            return None;
        }
        let g = self.regs[GENERAL];
        Some(if g & GEN_SINGLE == 0 {
            Antenna::Either
        } else if g & GEN_RFO2 != 0 {
            Antenna::Rfo2
        } else {
            Antenna::Rfo1
        })
    }

    /// The next virtual time (ns) an interrupt latches at, for a board to call
    /// [`SpiDevice::clock`] then so the IRQ pin rises on time.
    pub fn next_event_ns(&self) -> Option<u64> {
        let exchange = self.exchange.as_ref().and_then(|x| {
            if !x.answered {
                x.nre_ns
            } else if !x.started {
                Some(x.rxs_ns)
            } else {
                Some(x.rxe_ns)
            }
        });
        [self.dct_ns, exchange].into_iter().flatten().min()
    }

    fn set_default(&mut self) {
        self.regs = [0; 64];
        for (r, v) in POWER_ON {
            self.regs[r] = v;
        }
        self.fifo.clear();
        self.osc_since = None;
        self.dct_ns = None;
        self.exchange = None;
        self.update_field();
    }

    fn update_field(&mut self) {
        let field = self.field();
        if let Some(tag) = &mut self.tag {
            let reaches = match (field, tag.antenna) {
                (None, _) => false,
                (Some(Antenna::Either), _) | (_, Antenna::Either) => true,
                (Some(f), t) => f == t,
            };
            tag.power(reaches);
        }
    }

    fn osc_ok(&self) -> bool {
        self.osc_since.is_some_and(|t| self.now_ns >= t + OSC_START_NS)
    }

    /// Latch whatever has happened by now.
    fn advance(&mut self) {
        let now = self.now_ns;
        if self.dct_ns.is_some_and(|t| now >= t) {
            self.regs[IRQ_STATUS3] |= I_DCT;
            self.dct_ns = None;
        }
        let Some(x) = self.exchange.as_mut() else { return };
        if !x.answered {
            if x.nre_ns.is_some_and(|t| now >= t) {
                self.regs[IRQ_STATUS2] |= I_NRE;
                self.exchange = None;
            }
            return;
        }
        if !x.started && now >= x.rxs_ns {
            x.started = true;
            self.regs[IRQ_STATUS1] |= I_RXS;
        }
        if now >= x.rxe_ns {
            let x = self.exchange.take().unwrap();
            if x.check_crc && (x.reply_bits != 8 || !crc_ok(&x.reply)) {
                self.regs[IRQ_STATUS2] |= I_CRC;
            }
            let room = FIFO_DEPTH - self.fifo.len();
            self.fifo.extend(x.reply.iter().take(room));
            self.regs[IRQ_STATUS1] |= I_RXE;
        }
    }

    fn read_reg(&mut self, r: usize) -> u8 {
        match r {
            DISPLAY1 => {
                if self.osc_ok() {
                    OSC_OK
                } else {
                    0
                }
            }
            FIFO_STATUS1 => self.fifo.len() as u8,
            FIFO_STATUS2 => {
                if self.fifo.len() & 0x100 != 0 {
                    FIFO_COUNT_B8
                } else {
                    0
                }
            }
            IRQ_STATUS1..=IRQ_STATUS3 => std::mem::take(&mut self.regs[r]),
            IC_IDENTITY => IDENTITY,
            _ => self.regs[r],
        }
    }

    fn write_reg(&mut self, r: usize, v: u8) {
        match r {
            DISPLAY1..=DISPLAY3 | FIFO_STATUS1..=COLLISION | IRQ_STATUS1..=IC_IDENTITY => {}
            OPERATION => {
                self.regs[r] = v;
                if v & OP_EN == 0 {
                    self.osc_since = None;
                } else if self.osc_since.is_none() {
                    self.osc_since = Some(self.now_ns);
                }
                self.update_field();
            }
            GENERAL => {
                self.regs[r] = v;
                self.update_field();
            }
            _ => self.regs[r] = v,
        }
    }

    fn command(&mut self, code: u8) {
        match code {
            CMD_SET_DEFAULT => self.set_default(),
            CMD_STOP_ALL => {
                self.exchange = None;
                self.fifo.clear();
            }
            CMD_ADJUST_REGULATORS => self.dct_ns = Some(self.now_ns + ADJUST_NS),
            CMD_TRANSMIT_DATA => self.transmit(),
            _ => {}
        }
    }

    /// Transmit Data: the frame out of the FIFO, the tag's answer (if any) scheduled, and the
    /// no-response timer started.
    fn transmit(&mut self) {
        self.exchange = None;
        if self.regs[OPERATION] & OP_EN == 0 {
            return;
        }
        self.transmits += 1;
        let ntx = (self.regs[TX_FRAME1] as usize) << 5 | (self.regs[TX_FRAME2] >> 3) as usize;
        let nbtx = self.regs[TX_FRAME2] & 0x07;
        let n = (ntx + (nbtx != 0) as usize).min(self.fifo.len());
        let mut frame: Vec<u8> = self.fifo.drain(..n).collect();
        self.fifo.clear();
        let bits = if nbtx != 0 { nbtx } else { 8 };
        let om = self.regs[PROTOCOL] & OM_MASK;
        let crc = self.regs[PROTOCOL_TX1] & TX_CRC != 0 && bits == 8;
        let tx_ns = if om == OM_ISO15693 {
            // 1 of 4: 4096/fc a byte, its CRC included, and the SOF and EOF
            fc(4096 * (frame.len() as u64 + if crc { 2 } else { 0 }) + 2048)
        } else {
            if crc && om == OM_ISO14443A {
                let c = crc_a(&frame);
                frame.extend(c);
            }
            air_ns(frame.len(), bits)
        };
        let tx_end = self.now_ns + tx_ns;
        let ticks = (self.regs[NRT1] as u64) << 8 | self.regs[NRT2] as u64;
        let step = if self.regs[NRT_GPT_CONFIG] & NRT_STEP_4096FC != 0 { 4096 } else { 64 };
        let mut x = Exchange {
            nre_ns: (ticks != 0).then(|| tx_end + fc(ticks * step)),
            check_crc: self.regs[PROTOCOL_RX1] & RX_CRC != 0 && om == OM_ISO14443A,
            ..Exchange::default()
        };
        let reply = match &mut self.tag {
            Some(tag) if om == OM_ISO14443A => tag.hear(&frame, bits),
            _ => None,
        };
        if let Some(air) = reply.filter(|_| self.regs[OPERATION] & OP_RX_EN != 0) {
            let rxs = tx_end + air.delay_ns;
            if x.nre_ns.is_none_or(|t| rxs < t) {
                x.answered = true;
                x.rxs_ns = rxs;
                x.rxe_ns = rxs + air_ns(air.bytes.len(), air.bits);
                x.reply = air.bytes;
                x.reply_bits = air.bits;
            }
        }
        self.exchange = Some(x);
    }
}

impl SpiDevice for St25r100 {
    fn select(&mut self, _active: bool) {
        self.spi_op = None;
    }

    fn transfer(&mut self, mosi: u8) -> u8 {
        if self.reset {
            return 0;
        }
        self.advance();
        let Some(op) = self.spi_op else {
            self.spi_op = Some(mosi);
            match mosi {
                0x00..=0x3f => self.spi_at = mosi,
                0x80..=0xbf => self.spi_at = mosi & 0x3f,
                0x60..=0x7f => self.command(mosi),
                _ => {}
            }
            return 0;
        };
        match op {
            0x00..=0x3f => {
                self.write_reg(self.spi_at as usize, mosi);
                self.spi_at = (self.spi_at + 1) & 0x3f;
                0
            }
            0x80..=0xbf => {
                let v = self.read_reg(self.spi_at as usize);
                self.spi_at = (self.spi_at + 1) & 0x3f;
                v
            }
            FIFO => {
                if self.fifo.len() < FIFO_DEPTH {
                    self.fifo.push_back(mosi);
                }
                0
            }
            FIFO_READ => self.fifo.pop_front().unwrap_or(0),
            _ => 0,
        }
    }

    fn clock(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
        if !self.reset {
            self.advance();
        }
    }

    fn irq(&self) -> bool {
        !self.reset && (0..3).any(|i| self.regs[IRQ_STATUS1 + i] & !self.regs[IRQ_MASK1 + i] != 0)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    //! The host side is Pollen's driver (`nfc/src/st25r100.rs`, `tag.rs`, `vtag.rs` and
    //! `nfcd`'s poll, `Chip::select` in `main.rs`) transcribed: the same transactions in the same
    //! order, the same waits and timeouts, in virtual time.
    use super::*;
    use emu_core::snap::Snap;

    const TX_PARITY: u8 = 1 << 6;
    const RX_B_SOF_EOF: u8 = 0b0011_0000;
    const RX_PARITY: u8 = 1 << 3;
    const RX_ANTCL: u8 = 1 << 0;
    const I_COL: u8 = 1 << 6;
    const I_PAR: u8 = 1 << 2;
    const I_HFE: u8 = 1 << 1;
    const OP_AM_EN: u8 = 1 << 3;
    const NFCV_REGS: [usize; 7] = [PROTOCOL, RX_DIG, CORR1, CORR4, CORR5, TX_MOD, RX_ANA2];

    /// The driver's `Error`, as far as these tests tell them apart.
    #[derive(Debug, PartialEq)]
    enum Fail {
        NoTag,
        Tag(String),
        Collision,
        Desync(String),
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Proto {
        A,
        V,
    }

    /// `/dev/spidev1.0` and the clock: one spidev ioctl a transaction, its bytes at 5 MHz.
    struct Host {
        chip: St25r100,
        t: u64,
        proto: Proto,
        nfca: Vec<(usize, u8)>,
        log: Vec<Vec<u8>>,
    }

    impl Host {
        fn new() -> Self {
            Host { chip: St25r100::new(), t: 1_000_000, proto: Proto::A, nfca: vec![], log: vec![] }
        }
        fn xfer(&mut self, tx: &[u8], n: usize) -> Vec<u8> {
            self.chip.clock(self.t);
            self.chip.select(true);
            for &b in tx {
                self.chip.transfer(b);
            }
            let back = (0..n).map(|_| self.chip.transfer(0)).collect();
            self.chip.select(false);
            self.t += 20_000 + (tx.len() + n) as u64 * 1_600;
            self.log.push(tx.to_vec());
            back
        }
        fn sleep_us(&mut self, us: u64) {
            self.t += us * 1_000;
        }
        fn read(&mut self, r: usize) -> u8 {
            self.xfer(&[READ | r as u8], 1)[0]
        }
        fn write(&mut self, r: usize, v: &[u8]) {
            let mut tx = vec![r as u8];
            tx.extend(v);
            self.xfer(&tx, 0);
        }
        fn cmd(&mut self, c: u8) {
            self.xfer(&[c], 0);
        }
        fn irqs(&mut self) -> [u8; 3] {
            self.xfer(&[READ | IRQ_STATUS1 as u8], 3).try_into().unwrap()
        }
        /// `St25r100::wait`: test, give up past `limit_ms`, else sleep the 1 ms IRQ poll. How
        /// many tests it took.
        fn wait(&mut self, limit_ms: u64, mut done: impl FnMut(&mut Self) -> bool) -> Result<u32, Fail> {
            let until = self.t + limit_ms * 1_000_000;
            let mut polls = 0;
            loop {
                polls += 1;
                if done(self) {
                    return Ok(polls);
                }
                if self.t > until {
                    return Err(Fail::Desync("timed out".into()));
                }
                self.sleep_us(1_000);
            }
        }
        fn op_ready(&self) -> u8 {
            match self.proto {
                Proto::A => OP_EN,
                Proto::V => OP_EN | OP_AM_EN,
            }
        }

        /// `St25r100::begin`, on antenna One, which `nfcd` opens with.
        fn begin(&mut self) -> Result<(), Fail> {
            self.cmd(CMD_SET_DEFAULT);
            self.sleep_us(2_000);
            let id = self.read(IC_IDENTITY);
            assert_eq!(id >> 3, 0b10101, "the driver's ic_type check");
            self.write(GENERAL, &[GEN_SINGLE]);
            let tx_driver = self.read(TX_DRIVER);
            self.write(TX_DRIVER, &[tx_driver & !0x0f]);
            self.write(OPERATION, &[OP_EN]);
            let polls = self.wait(20, |h| h.read(DISPLAY1) & OSC_OK != 0)?;
            assert!(polls > 1, "the oscillator takes a while");
            self.irqs();
            self.write(OPERATION, &[OP_EN | OP_RX_EN | OP_TX_EN]);
            self.cmd(CMD_ADJUST_REGULATORS);
            let polls = self
                .wait(200, |h| h.irqs()[2] & I_DCT != 0)
                .expect("no 'carrying on with the power-on regulator setting'");
            assert!(polls > 1 && polls < 50, "{polls}");
            self.read(0x02);
            self.read(DISPLAY1);
            self.write(CORR1, &[0xc3]);
            let corr5 = self.read(CORR5);
            self.write(CORR5, &[(corr5 & !0x07) | 0x02]);
            self.nfca = NFCV_REGS.iter().map(|&r| (r, self.read(r))).collect();
            self.proto = Proto::A;
            self.write(OPERATION, &[OP_EN]);
            Ok(())
        }

        /// `St25r100::set_proto`.
        fn set_proto(&mut self, proto: Proto) {
            if proto == self.proto {
                return;
            }
            let was = |h: &Host, r| h.nfca.iter().find(|(at, _)| *at == r).unwrap().1;
            let values = match proto {
                Proto::A => self.nfca.clone(),
                Proto::V => vec![
                    (PROTOCOL, (was(self, PROTOCOL) & !0x0f) | 0x05),
                    (RX_DIG, (was(self, RX_DIG) & !0x7c) | 0x08),
                    (CORR1, 0xc0),
                    (CORR4, 0xaa),
                    (CORR5, (was(self, CORR5) & !0x17) | 0x14),
                    (TX_MOD, (was(self, TX_MOD) & !0xf1) | 0x41),
                    (RX_ANA2, (was(self, RX_ANA2) & !0x0f) | 0x04),
                ],
            };
            for (r, v) in values {
                self.write(r, &[v]);
            }
            self.proto = proto;
            let op = self.read(OPERATION);
            let am = self.op_ready() & OP_AM_EN;
            self.write(OPERATION, &[(op & !OP_AM_EN) | am]);
        }

        /// `St25r100::set_antenna`: 1 or 2.
        fn set_antenna(&mut self, pair: u8) {
            let ready = self.op_ready();
            self.write(OPERATION, &[ready]);
            self.write(GENERAL, &[if pair == 1 { GEN_SINGLE } else { GEN_SINGLE | GEN_RFO2 }]);
        }

        /// `Reader::reset_field`.
        fn reset_field(&mut self) {
            let ready = self.op_ready();
            self.write(OPERATION, &[ready]);
            self.sleep_us(10_000);
            self.write(OPERATION, &[ready | OP_RX_EN | OP_TX_EN]);
            self.sleep_us(5_000);
        }

        /// `Reader::transceive`.
        fn transceive(&mut self, data: &[u8], timeout_ms: u64, tx_bits: u8, crc: bool, rx_crc: bool) -> Result<Vec<u8>, Fail> {
            self.cmd(CMD_STOP_ALL);
            self.cmd(0x66);
            self.write(PROTOCOL_TX1, &[TX_PARITY | if crc { TX_CRC } else { 0 }]);
            let mut rx = RX_B_SOF_EOF | RX_PARITY | if rx_crc { RX_CRC } else { 0 };
            if self.proto == Proto::V {
                rx |= RX_ANTCL;
            }
            self.write(PROTOCOL_RX1, &[rx]);
            let fine = timeout_ms as f64 * 1000.0 / (64.0 / 13.56);
            let (step, ticks) = if fine <= 65535.0 {
                (0, (fine.ceil() as u64).clamp(1, 0xffff) as u16)
            } else {
                (1, ((fine / 64.0).ceil() as u64).clamp(1, 0xffff) as u16)
            };
            let [hi, lo] = ticks.to_be_bytes();
            self.write(NRT_GPT_CONFIG, &[step, hi, lo]);
            let (ntx, nbtx) = if tx_bits >= 8 { (data.len() as u16, 0) } else { (data.len() as u16 - 1, tx_bits) };
            self.write(TX_FRAME1, &[(ntx >> 5) as u8, ((ntx & 0x1f) as u8) << 3 | nbtx]);
            self.write(FIFO as usize, data);
            self.cmd(CMD_TRANSMIT_DATA);
            let until = self.t + (timeout_ms + 20) * 1_000_000;
            let mut seen = [0u8; 3];
            loop {
                let irq = self.irqs();
                for (s, i) in seen.iter_mut().zip(irq) {
                    *s |= i;
                }
                let [i1, i2, _] = seen;
                if i1 & I_COL != 0 {
                    return Err(Fail::Collision);
                }
                if i2 & (I_HFE | I_CRC | I_PAR) != 0 {
                    return Err(Fail::Tag(format!("IRQ status 2 {i2:02x}")));
                }
                if i1 & I_RXE != 0 {
                    break;
                }
                if i2 & I_NRE != 0 && i1 & I_RXS == 0 {
                    return Err(Fail::NoTag);
                }
                if self.t > until {
                    return Err(Fail::Desync(format!("no end of exchange (IRQ {seen:02x?})")));
                }
                self.sleep_us(1_000);
            }
            let status = self.xfer(&[READ | FIFO_STATUS1 as u8], 2);
            let count = status[0] as usize | ((status[1] >> 6 & 1) as usize) << 8;
            let mut answer = if count > 0 { self.xfer(&[FIFO_READ], count) } else { vec![] };
            if rx_crc {
                answer.truncate(answer.len().saturating_sub(2));
            }
            Ok(answer)
        }

        /// `tag::select_tag`.
        fn select_tag(&mut self) -> Result<(Vec<u8>, u8), Fail> {
            self.reset_field();
            let atqa = self.transceive(&[0x52], 5, 7, false, false)?;
            assert_eq!(atqa.len(), 2);
            let mut uid = vec![];
            for sel in SEL {
                let a = self.transceive(&[sel, 0x20], 5, 8, false, false)?;
                let [a, b, c, d, bcc] = a[..] else { return Err(Fail::Tag(format!("{a:02x?}"))) };
                if bcc != a ^ b ^ c ^ d {
                    return Err(Fail::Collision);
                }
                let sak = self.transceive(&[sel, 0x70, a, b, c, d, bcc], 5, 8, true, true)?;
                let [sak] = sak[..] else { return Err(Fail::Tag(format!("SAK {sak:02x?}"))) };
                if a == CASCADE_TAG {
                    uid.extend([b, c, d]);
                } else {
                    uid.extend([a, b, c, d]);
                }
                if sak & 0x04 == 0 {
                    return Ok((uid, sak));
                }
            }
            Err(Fail::Tag("UID still incomplete".into()))
        }

        /// `nfcd`'s `Chip::select`: both antennas, ISO 14443A then ISO 15693 on each. The UID,
        /// the SAK and the antenna (1 or 2) of a tag found.
        fn poll(&mut self) -> Result<(Vec<u8>, u8, u8), Fail> {
            self.set_proto(Proto::A);
            let mut last = Fail::NoTag;
            for pair in [1, 2] {
                self.set_antenna(pair);
                match self.select_tag() {
                    Ok((uid, sak)) => return Ok((uid, sak, pair)),
                    Err(e @ Fail::Desync(_)) => return Err(e),
                    Err(_) => {}
                }
                self.set_proto(Proto::V);
                self.reset_field();
                match self.transceive(&[0x26, 0x01, 0x00], 20, 8, true, true) {
                    Ok(a) => panic!("ISO 15693 answered {a:02x?}"),
                    Err(e @ Fail::Desync(_)) => return Err(e),
                    Err(e) => last = e,
                }
                self.set_proto(Proto::A);
            }
            Err(last)
        }

        fn read_pages(&mut self, page: u8) -> Result<Vec<u8>, Fail> {
            let a = self.transceive(&[T2_READ, page], 10, 8, true, true)?;
            assert_eq!(a.len(), 16);
            Ok(a)
        }

        /// `tag::read_ndef_area`, for a message the first four READs cover.
        fn read_ndef_area(&mut self) -> Result<Vec<u8>, Fail> {
            let mut data = self.read_pages(4)?;
            let needed = match data[..] {
                [0x03, 0xff, hi, lo, ..] => 4 + u16::from_be_bytes([hi, lo]) as usize + 1,
                [0x03, len, ..] => 2 + len as usize + 1,
                _ => panic!("no NDEF TLV"),
            };
            while data.len() < needed {
                let page = 4 + (data.len() / 4) as u8;
                data.extend(self.read_pages(page)?);
            }
            Ok(data)
        }
    }

    const UID: [u8; 7] = [0x04, 0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0x80];

    fn pairing_tag() -> Tag {
        Tag::ntag215(UID, &text_record("microduck_gamepad_pairing")).unwrap()
    }

    #[test]
    fn crc_a_matches_what_tags_send() {
        assert_eq!(crc_a(&[0x00]), [0xfe, 0x51], "an NTAG's SAK");
        assert_eq!(crc_a(&[0x04]), [0xda, 0x17], "the SAK of a level with more UID");
        assert_eq!(crc_a(&[0x08]), [0xb6, 0xdd], "a MIFARE Classic's SAK");
        assert_eq!(crc_a(&[0x30, 0x04]), [0x26, 0xee], "READ page 4");
        assert_eq!(crc_a(&[0x50, 0x00]), [0x57, 0xcd], "HLTA");
    }

    #[test]
    fn spi_framing_reads_writes_auto_increments_and_answers_the_identity() {
        let mut h = Host::new();
        assert_eq!(h.xfer(&[0xbf], 1), [0xa9]);
        assert_eq!(h.read(CORR1), 0x91);
        h.write(NRT_GPT_CONFIG, &[0x01, 0x04, 0x24]);
        assert_eq!(h.xfer(&[READ | NRT_GPT_CONFIG as u8], 3), [0x01, 0x04, 0x24]);
        h.write(IC_IDENTITY, &[0x00]);
        assert_eq!(h.read(IC_IDENTITY), 0xa9, "read-only");
        h.write(FIFO as usize, &[1, 2, 3]);
        assert_eq!(h.xfer(&[READ | FIFO_STATUS1 as u8], 2), [3, 0]);
        assert_eq!(h.xfer(&[FIFO_READ], 3), [1, 2, 3]);
        h.write(FIFO as usize, &[0; 300]);
        assert_eq!(h.xfer(&[READ | FIFO_STATUS1 as u8], 2), [0, FIFO_COUNT_B8], "256: full");
        h.cmd(CMD_STOP_ALL);
        assert_eq!(h.read(FIFO_STATUS1), 0);
        h.write(TX_MOD, &[0x41]);
        h.cmd(CMD_SET_DEFAULT);
        assert_eq!(h.read(TX_MOD), 0x70, "Set Default");
    }

    /// `begin`, byte for byte: the identity accepted, the oscillator and the regulators each
    /// waited for and arriving, what it reads back what it wrote.
    #[test]
    fn nfcd_brings_the_reader_up() {
        let mut h = Host::new();
        h.begin().unwrap();
        assert_eq!(h.read(TX_DRIVER) & 0x0f, 0, "full strength");
        assert_eq!(h.read(CORR1), 0xc3);
        assert_eq!(h.read(CORR5) & 0x07, 0x02);
        assert_eq!(h.read(GENERAL), GEN_SINGLE);
        assert_eq!(h.read(OPERATION), OP_EN, "ready, field off");
        assert_eq!(h.chip.field(), None);
        assert_eq!(h.irqs(), [0, 0, 0], "nothing left latched");
        assert!(!h.chip.irq());
        let log = &h.log;
        assert_eq!(log[0], [CMD_SET_DEFAULT]);
        assert_eq!(log[1], [0xbf]);
        assert_eq!(log[2], [0x01, 0x20]);
    }

    /// Every ask of a poll with nothing there ends in the no-response timer, after the timeout
    /// asked, on both antennas and both protocols — and a poll costs what Pollen measured.
    #[test]
    fn a_poll_with_no_tag_is_no_response_every_time() {
        let mut h = Host::new();
        h.begin().unwrap();
        for _ in 0..5 {
            let t0 = h.t;
            assert_eq!(h.poll(), Err(Fail::NoTag));
            let ms = (h.t - t0) / 1_000_000;
            assert!((100..130).contains(&ms), "a poll took {ms} ms");
            h.sleep_us(90_000);
        }
        // one exchange alone: I_nre within a millisecond of the 5 ms asked, no I_rxs
        h.set_antenna(1);
        h.reset_field();
        let t0 = h.t;
        assert_eq!(h.transceive(&[0x52], 5, 7, false, false), Err(Fail::NoTag));
        let us = (h.t - t0) / 1_000;
        assert!((5_000..6_700).contains(&us), "{us} µs");
        assert_eq!(h.chip.transmits, 21);
    }

    #[test]
    fn the_irq_pin_follows_the_latched_unmasked_bits() {
        let mut h = Host::new();
        h.begin().unwrap();
        h.set_antenna(1);
        h.reset_field();
        h.cmd(CMD_STOP_ALL);
        h.write(PROTOCOL_TX1, &[TX_PARITY]);
        h.write(NRT_GPT_CONFIG, &[0, 0x04, 0x24]);
        h.write(TX_FRAME1, &[0, 7]);
        h.write(FIFO as usize, &[0x52]);
        h.cmd(CMD_TRANSMIT_DATA);
        let at = h.chip.next_event_ns().unwrap();
        assert!(at > h.t && at < h.t + 6_000_000);
        h.chip.clock(at - 1);
        assert!(!h.chip.irq());
        h.chip.clock(at);
        assert!(h.chip.irq(), "I_nre");
        h.write(IRQ_MASK1 + 1, &[I_NRE]);
        assert!(!h.chip.irq(), "masked");
        h.write(IRQ_MASK1 + 1, &[0]);
        assert!(h.chip.irq());
        assert_eq!(h.irqs(), [0, I_NRE, 0]);
        assert!(!h.chip.irq(), "cleared by the read");
    }

    /// A pairing tag on the head's antenna: not seen on the beak's, then selected through both
    /// cascade levels and its NDEF read back, as `nfcd` reads it.
    #[test]
    fn a_tag_presented_is_selected_and_its_ndef_read() {
        let mut h = Host::new();
        h.begin().unwrap();
        assert_eq!(h.poll(), Err(Fail::NoTag));
        h.chip.present(Some(pairing_tag()));
        let (uid, sak, pair) = h.poll().unwrap();
        assert_eq!((uid.as_slice(), sak, pair), (&UID[..], 0x00, 2));
        let area = h.read_ndef_area().unwrap();
        let message = text_record("microduck_gamepad_pairing");
        assert_eq!(area[..2], [0x03, message.len() as u8]);
        assert_eq!(area[2..2 + message.len()], message[..]);
        assert_eq!(area[2 + message.len()], 0xfe);
        assert_eq!(&area[2 + 7..2 + message.len()], b"microduck_gamepad_pairing");
        // left there, it is found again the next poll; taken away, it is gone
        assert_eq!(h.poll().unwrap().0, UID);
        h.chip.present(None);
        assert_eq!(h.poll(), Err(Fail::NoTag));
        h.chip.present(Some(pairing_tag().on(Antenna::Rfo1)));
        assert_eq!(h.poll().unwrap().2, 1, "the beak's");
    }

    /// `tag::write_ndef_area` (`nfc.write`): the capability container read, pages written and
    /// ACKed, read back the same.
    #[test]
    fn a_tag_is_written_and_reads_back() {
        let mut h = Host::new();
        h.begin().unwrap();
        h.chip.present(Some(pairing_tag()));
        h.poll().unwrap();
        let cc = h.read_pages(3).unwrap();
        assert_eq!(cc[..4], NTAG215_CC);
        let message = text_record("walk_mode");
        let mut tlv = vec![0x03, message.len() as u8];
        tlv.extend(&message);
        tlv.push(0xfe);
        tlv.resize(tlv.len().next_multiple_of(4), 0);
        for (page, bytes) in (4u8..).zip(tlv.chunks(4)) {
            let mut frame = vec![T2_WRITE, page];
            frame.extend(bytes);
            let t0 = h.t;
            assert_eq!(h.transceive(&frame, 10, 8, true, false).unwrap(), [ACK]);
            assert!(h.t - t0 > WRITE_NS);
        }
        assert_eq!(h.read_ndef_area().unwrap()[..tlv.len()], tlv[..]);
        assert_eq!(h.chip.tag().unwrap().ndef_message().unwrap(), message);
        // the UID pages refuse: a NAK, after which the tag is back in IDLE
        assert_eq!(h.transceive(&[T2_WRITE, 0, 1, 2, 3, 4], 10, 8, true, false).unwrap(), [NAK_ARGUMENT]);
        assert!(matches!(h.read_pages(4), Err(Fail::NoTag)));
        // a NAK where a CRC is checked is a CRC error
        h.poll().unwrap();
        assert!(matches!(h.transceive(&[T2_READ, 200], 10, 8, true, true), Err(Fail::Tag(_))));
    }

    #[test]
    fn the_tag_follows_iso14443_3() {
        let mut h = Host::new();
        h.begin().unwrap();
        h.chip.present(Some(pairing_tag().on(Antenna::Either)));
        h.set_antenna(1);
        h.select_tag().unwrap();
        assert_eq!(h.transceive(&[T2_GET_VERSION], 5, 8, true, true).unwrap(), NTAG215_VERSION);
        let head = h.transceive(&[T2_FAST_READ, 0, 15], 80, 8, true, true).unwrap();
        assert_eq!(head.len(), 64);
        assert_eq!(head[..4], h.chip.tag().unwrap().pages()[0]);
        // the whole user memory is more than the FIFO holds: it comes back cut at 256 bytes
        let all = h.transceive(&[T2_FAST_READ, 4, 129], 80, 8, true, true).unwrap();
        assert_eq!(all.len(), FIFO_DEPTH - 2);
        // HLTA: no answer; then REQA leaves it be and WUPA wakes it
        assert_eq!(h.transceive(&[HLTA, 0], 5, 8, true, false), Err(Fail::NoTag));
        assert_eq!(h.transceive(&[REQA], 5, 7, false, false), Err(Fail::NoTag));
        assert_eq!(h.transceive(&[WUPA], 5, 7, false, false).unwrap(), [0x44, 0x00]);
        // anticollision with part of the UID known
        let cl1 = h.transceive(&[0x93, 0x40, 0x88, 0x04], 5, 8, false, false).unwrap();
        assert_eq!(cl1, [0xa1, 0xb2, 0x88 ^ 0x04 ^ 0xa1 ^ 0xb2]);
        // a READ in READY is not understood: silence, and back to HALT, where it was woken from
        assert_eq!(h.transceive(&[T2_READ, 4], 5, 8, false, false), Err(Fail::NoTag));
        assert_eq!(h.transceive(&[REQA], 5, 7, false, false), Err(Fail::NoTag));
        // the field off and on: IDLE again, so REQA answers
        h.reset_field();
        assert_eq!(h.transceive(&[REQA], 5, 7, false, false).unwrap(), [0x44, 0x00]);
        // rolled over from the last page; PWD and PACK read as zeros
        h.reset_field();
        h.select_tag().unwrap();
        let tail = h.read_pages(133).unwrap();
        assert_eq!(tail[..8], [0; 8]);
        assert_eq!(tail[8..12], h.chip.tag().unwrap().pages()[0]);
        // ISO 15693 framing: the NTAG says nothing
        h.set_proto(Proto::V);
        h.reset_field();
        assert_eq!(h.transceive(&[0x26, 0x01, 0x00], 20, 8, true, true), Err(Fail::NoTag));
    }

    #[test]
    fn a_four_byte_uid_is_one_level() {
        let mut tag = pairing_tag();
        tag.uid = vec![0x12, 0x34, 0x56, 0x78];
        tag.sak = 0x08;
        let mut h = Host::new();
        h.begin().unwrap();
        h.chip.present(Some(tag));
        assert_eq!(h.poll().unwrap(), (vec![0x12, 0x34, 0x56, 0x78], 0x08, 2));
    }

    #[test]
    fn reset_holds_the_chip_deaf() {
        let mut h = Host::new();
        h.begin().unwrap();
        h.write(CORR1, &[0x12]);
        h.chip.set_reset(true);
        assert_eq!(h.read(IC_IDENTITY), 0);
        h.chip.set_reset(false);
        assert_eq!(h.read(IC_IDENTITY), 0xa9);
        assert_eq!(h.read(CORR1), 0x91, "power-on again");
        assert_eq!(h.read(DISPLAY1) & OSC_OK, 0);
    }

    #[test]
    fn a_snapshot_keeps_the_selected_tag() {
        let mut h = Host::new();
        h.begin().unwrap();
        h.chip.present(Some(pairing_tag()));
        h.poll().unwrap();
        let mut w = emu_core::snap::W::default();
        h.chip.save(&mut w);
        let mut back = St25r100::new();
        back.load(&mut emu_core::snap::R::new(&w.0)).unwrap();
        h.chip = back;
        assert_eq!(h.read_ndef_area().unwrap()[2..4], [0xd1, 0x01], "still selected");
    }

    #[test]
    fn a_message_too_long_for_an_ntag215_is_refused() {
        assert!(Tag::ntag215(UID, &[0; 491]).is_ok());
        assert!(Tag::ntag215(UID, &[0; 492]).is_err());
        let long = Tag::ntag215(UID, &text_record(&"a".repeat(300))).unwrap();
        assert_eq!(long.ndef_message().unwrap(), text_record(&"a".repeat(300)));
    }
}
