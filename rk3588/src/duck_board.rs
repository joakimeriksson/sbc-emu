//! The Microduck's identity, as its factory gives it: the RK3566's OTP (whose 16-byte chip id the
//! kernel's `rockchip-cpuinfo` turns into `/proc/cpuinfo`'s `Serial`, the value the robot's first
//! name, voice and remote-access id hang off) and the face board's ID EEPROM (an FT24C32A on I2C1
//! at 0x50, `atmel,24c32`, read-only), which carries the label serial and the setup code
//! `md1:<first name>:<64 hex>` that `btd` and `duck-gateway` authenticate against.
//!
//! The emulator plays the factory: `--identity FILE` keeps one emulated duck's chip id, label
//! serial and setup key, made at random the first time, so the duck keeps its name and its setup
//! code (what `duckctl open` asks for) from one run to the next. Without it the OTP reads as blank
//! and there is no EEPROM, as on a board that never saw the factory.
use crate::i2c::Rk3xI2c;
use peripherals::i2c::I2cDevice;

pub const OTP: u64 = 0xfe38_c000;
pub const OTP_SIZE: u64 = 0x4000;
pub const I2C1: u64 = 0xfe5a_0000;
pub const I2C1_IRQ: usize = 32 + 0x2f;
pub const EEPROM_ADDRESS: u8 = 0x50;
pub const EEPROM_SIZE: usize = 4096;

/// One duck's factory identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The OTP's chip id (16 bytes at OTP offset 0x0a).
    pub otp_id: [u8; 16],
    /// The label serial: SKU (9) + year (2) + week (2) + unit (5), 18 ASCII digits.
    pub label: String,
    /// The setup code's key.
    pub key: [u8; 32],
}

/// Linux's `crc32(seed, ...)`: CRC-32 (reflected 0xEDB88320) with no inversion on either end.
fn linux_crc32(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

impl Identity {
    /// `/proc/cpuinfo`'s `Serial`, as `rockchip-cpuinfo` derives it from the chip id and arm64's
    /// cpuinfo prints it (`%08x%08x`, high then low).
    pub fn serial(&self) -> String {
        let e = &self.otp_id;
        let mut buf = [0u8; 16];
        for i in 0..8 {
            buf[i] = e[1 + (i << 1)];
            buf[i + 8] = e[i << 1];
        }
        let low = linux_crc32(0, &buf[..8]);
        let high = linux_crc32(low, &buf[8..]);
        format!("{high:08x}{low:08x}")
    }

    /// The robot's first name: `duck-` and the first two bytes of the serial's SHA-256
    /// (robotd-params' `serial::first_name`).
    pub fn first_name(&self) -> String {
        let d = sha256(self.serial().as_bytes());
        format!("duck-{:02x}{:02x}", d[0], d[1])
    }

    /// The setup code, `md1:<first name>:<key>`.
    pub fn setup_code(&self) -> String {
        format!("md1:{}:{}", self.first_name(), hex(&self.key))
    }

    /// The EEPROM as the factory programs it: label serial, `:`, setup code, then erased (0xFF).
    pub fn eeprom(&self) -> Vec<u8> {
        let mut e = vec![0xFF; EEPROM_SIZE];
        let line = format!("{}:{}", self.label, self.setup_code());
        e[..line.len()].copy_from_slice(line.as_bytes());
        e
    }

    /// Parse the identity file.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (mut otp, mut label, mut key) = (None, None, None);
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (k, v) = line.split_once(char::is_whitespace).ok_or_else(|| format!("`{line}`: expected KEY VALUE"))?;
            let v = v.trim();
            match k {
                "otp-id" => otp = Some(unhex::<16>(v).ok_or("otp-id: 32 hex characters")?),
                "label" => {
                    if v.len() != 18 || !v.bytes().all(|b| b.is_ascii_digit()) || v.bytes().all(|b| b == b'0') {
                        return Err("label: 18 digits, not all zero".into());
                    }
                    label = Some(v.to_string());
                }
                "key" => key = Some(unhex::<32>(v).ok_or("key: 64 hex characters")?),
                _ => return Err(format!("unknown key `{k}`")),
            }
        }
        Ok(Self { otp_id: otp.ok_or("no otp-id")?, label: label.ok_or("no label")?, key: key.ok_or("no key")? })
    }

    /// The identity file's text.
    pub fn text(&self) -> String {
        format!(
            "# One emulated Microduck's factory identity (sbc-emu --identity): its RK3566's OTP chip id,\n\
             # the label serial and the setup key in its ID EEPROM. Made at random once; keep it to keep\n\
             # the duck's name ({}) and setup code. The key is the duck's secret: share it like one.\n\
             otp-id {}\nlabel {}\nkey {}\n",
            self.first_name(),
            hex(&self.otp_id),
            self.label,
            hex(&self.key)
        )
    }

    /// A new duck: random chip id and key; a label of Pollen's SKU shape with this year's week.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn random() -> Result<Self, String> {
        use std::io::Read;
        let mut r = [0u8; 16 + 32 + 4];
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut r)).map_err(|e| format!("/dev/urandom: {e}"))?;
        let mut otp_id = [0u8; 16];
        otp_id.copy_from_slice(&r[..16]);
        let mut key = [0u8; 32];
        key.copy_from_slice(&r[16..48]);
        let unit = u32::from_le_bytes([r[48], r[49], r[50], r[51]]) % 100_000;
        // SKU 9 digits (an emulated one), year 26, week 51, then the unit
        let label = format!("{:09}{:02}{:02}{:05}", 999_000_001u32, 26, 51, unit.max(1));
        Ok(Self { otp_id, label, key })
    }

    /// The identity at `path`, made (and written there) if the file does not exist yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_or_create(path: &str) -> Result<(Self, bool), String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map(|i| (i, false)).map_err(|e| format!("{path}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = Self::random()?;
                std::fs::write(path, id.text()).map_err(|e| format!("{path}: {e}"))?;
                Ok((id, true))
            }
            Err(e) => Err(format!("{path}: {e}")),
        }
    }
}

/// SHA-256, for the first name (a few bytes, once per boot).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// --- the OTP controller (`rockchip,rk3568-otp`, Linux `rockchip-otp`'s rk3568 path) ---
const OTPC_USER_ADDR: u64 = 0x0104;
const OTPC_USER_QP: u64 = 0x0120;
const OTPC_USER_Q: u64 = 0x0124;
const OTPC_INT_STATUS: u64 = 0x0304;
/// SBPI and user reads are done at once
const OTPC_DONE: u32 = (1 << 1) | (1 << 2);
pub const OTP_BYTES: usize = 0x200;

/// The OTP: reads two bytes per address (`OTPC_USER_ADDR`), each command done at once.
pub struct Otp {
    pub data: [u8; OTP_BYTES],
    addr: u32,
}

impl Otp {
    /// An RK3566's OTP: cpu code 0x3566 at 2, and `id` (the chip id) at 0x0a.
    pub fn new(id: Option<&Identity>) -> Self {
        let mut data = [0u8; OTP_BYTES];
        data[2] = 0x35;
        data[3] = 0x66;
        if let Some(id) = id {
            data[0x0a..0x1a].copy_from_slice(&id.otp_id);
        }
        Self { data, addr: 0 }
    }
    pub fn read(&mut self, off: u64) -> u32 {
        match off {
            OTPC_INT_STATUS => OTPC_DONE,
            OTPC_USER_QP => 0,
            OTPC_USER_Q => {
                let a = (self.addr as usize & 0xffff) * 2;
                u32::from(*self.data.get(a).unwrap_or(&0)) | u32::from(*self.data.get(a + 1).unwrap_or(&0)) << 8
            }
            _ => 0,
        }
    }
    pub fn write(&mut self, off: u64, v: u32) {
        if off == OTPC_USER_ADDR {
            self.addr = v & 0xffff;
        }
    }
}
emu_core::snap_struct!(Otp { addr } skip { data });

/// A 24C32 (4 KiB, two address bytes), read-only as the at24 driver is told it is.
pub struct At24c32 {
    pub mem: Vec<u8>,
    ptr: u16,
    addr_bytes: u8,
}

impl At24c32 {
    pub fn new(mem: Vec<u8>) -> Self {
        Self { mem, ptr: 0, addr_bytes: 0 }
    }
}

impl I2cDevice for At24c32 {
    fn start(&mut self, read: bool) -> bool {
        if !read {
            self.addr_bytes = 0;
        }
        true
    }
    fn write(&mut self, byte: u8) -> bool {
        match self.addr_bytes {
            0 => self.ptr = (u16::from(byte) << 8) | (self.ptr & 0xff),
            1 => self.ptr = (self.ptr & 0xff00) | u16::from(byte),
            _ => {} // the write-protect pin is held: data bytes do not program
        }
        self.addr_bytes = self.addr_bytes.saturating_add(1);
        true
    }
    fn read(&mut self) -> u8 {
        let b = self.mem[self.ptr as usize % self.mem.len()];
        self.ptr = self.ptr.wrapping_add(1) % self.mem.len() as u16;
        b
    }
}
emu_core::snap_struct!(At24c32 { ptr, addr_bytes } skip { mem });

/// The identity's devices: the OTP and I2C1 with the ID EEPROM.
pub struct DuckBoard {
    pub otp: Otp,
    pub i2c1: Rk3xI2c,
    pub identity: Option<Identity>,
    pub now: u64,
}

impl DuckBoard {
    pub fn new(identity: Option<Identity>) -> Self {
        let mut i2c1 = Rk3xI2c::default();
        if let Some(id) = &identity {
            i2c1.attach(EEPROM_ADDRESS, Box::new(At24c32::new(id.eeprom())));
        }
        Self { otp: Otp::new(identity.as_ref()), i2c1, identity, now: 0 }
    }
    pub fn contains(addr: u64) -> bool {
        (OTP..OTP + OTP_SIZE).contains(&addr) || (I2C1..I2C1 + 0x1000).contains(&addr)
    }
    pub fn read(&mut self, addr: u64) -> u32 {
        if (OTP..OTP + OTP_SIZE).contains(&addr) {
            self.otp.read(addr - OTP)
        } else {
            self.i2c1.now_ns = self.now;
            self.i2c1.read(addr - I2C1)
        }
    }
    pub fn write(&mut self, addr: u64, v: u32) {
        if (OTP..OTP + OTP_SIZE).contains(&addr) {
            self.otp.write(addr - OTP, v)
        } else {
            self.i2c1.now_ns = self.now;
            self.i2c1.write(addr - I2C1, v)
        }
    }
    pub fn lines(&self) -> [(usize, bool); 1] {
        [(I2C1_IRQ, self.i2c1.irq())]
    }
}
emu_core::snap_struct!(DuckBoard { otp, i2c1, now } skip { identity });

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_answer() {
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn linux_crc32_has_no_inversion() {
        // zlib's crc32 of "123456789" is 0xcbf43926 = !crc32_le(!0, ..); Linux's crc32(0, ..) is raw
        assert_eq!(!linux_crc32(!0, b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn identity_round_trips_and_names_itself() {
        let id = Identity { otp_id: [7; 16], label: "999000001265100042".into(), key: [0xab; 32] };
        assert_eq!(Identity::parse(&id.text()).unwrap(), id);
        assert!(id.first_name().starts_with("duck-") && id.first_name().len() == 9);
        let e = id.eeprom();
        assert_eq!(&e[..19], b"999000001265100042:");
        assert!(std::str::from_utf8(&e[19..19 + 4]).unwrap() == "md1:");
        assert_eq!(e[EEPROM_SIZE - 1], 0xFF);
    }

    #[test]
    fn otp_reads_the_chip_id_two_bytes_at_a_time() {
        let id = Identity { otp_id: *b"0123456789abcdef", label: "999000001265100042".into(), key: [0; 32] };
        let mut otp = Otp::new(Some(&id));
        otp.write(OTPC_USER_ADDR, 0xffff_0000 | 5); // bytes 0x0a, 0x0b
        assert_eq!(otp.read(OTPC_USER_Q), u32::from(b'0') | u32::from(b'1') << 8);
        otp.write(OTPC_USER_ADDR, 0xffff_0000 | 1); // the cpu code
        assert_eq!(otp.read(OTPC_USER_Q), 0x6635);
        assert_eq!(otp.read(OTPC_INT_STATUS) & 0x6, 0x6);
    }

    /// The guest may set the pointer to 0xffff: the read after it wraps, it doesn't overflow.
    #[test]
    fn eeprom_pointer_wraps_from_0xffff() {
        let mut e = At24c32::new((0..=255u8).cycle().take(EEPROM_SIZE).collect());
        e.start(false);
        e.write(0xff);
        e.write(0xff);
        e.start(true);
        assert_eq!(e.read(), (0xffff % EEPROM_SIZE % 256) as u8);
        assert_eq!(e.read(), 0);
    }

    #[test]
    fn eeprom_reads_from_a_two_byte_address() {
        let mut e = At24c32::new((0..=255u8).cycle().take(EEPROM_SIZE).collect());
        e.start(false);
        e.write(0x01);
        e.write(0x02);
        e.start(true);
        assert_eq!(e.read(), 0x02);
        assert_eq!(e.read(), 0x03);
    }
}
