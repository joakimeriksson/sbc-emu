//! `--camera-feed tcp:HOST:PORT`: the Microduck's senses of the world outside the emulator, from
//! duck-sim: the light that reaches its camera sensor, the distances its time-of-flight sensor
//! measures, and the NFC tag held to it. Each message is a 16-byte header (4-byte magic, u16, u16,
//! u32 sequence, u32 payload length, little-endian) and its payload:
//!
//! - `DKCF` width, height: a picture, RGB24 rows, top first;
//! - `DKTF` 8, 8: a depth frame, 64 u16 millimetres, row-major as the VL53L8CX numbers its zones
//!   (0: nothing within range);
//! - `DKNF` antenna, 0: an NFC tag holding one NDEF Text record, the payload's UTF-8 text, at
//!   antenna 1 (RFO1, the beak) or 2 (RFO2, the head); antenna 0 takes the tag away;
//! - `DKAF` rate, 1: what the microphones hear next, mono i16 samples at `rate` Hz (`crate::mic`:
//!   the face-mic PDM pair and the RK809's ADC record it);
//! - `DKHI` 10, 0: the head's motion for the face board's LSM6DSV16X (`duck_face`), ten f32 in
//!   the chip's own axes (duck-sim applies the mount): orientation w, x, y, z (chip -> world, z
//!   up), angular rate (rad/s) and specific force (m/s²);
//! - `DKBT` pressed, 0: the face board's button, held (1) or let go (0).
//!
//! The other way, to duck-sim, the board sends `DKLS` 12, 0: what the face LEDs show
//! (`duck_face::DuckFace::leds`), 12 bytes 0..=255, whenever it changes (at most every 30 ms).
//!
//! A host thread keeps the latest of each (and queues the sound); the devices read them in virtual time, so a slow guest
//! skips pictures rather than lagging, and a feed that stops leaves the sensors where they were.
use std::sync::{Arc, Mutex};

/// A picture: `w` x `h` RGB24, top row first.
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
    pub seq: u32,
}

/// The head's motion at one instant, in the head IMU chip's axes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HeadMotion {
    pub quat: [f64; 4],
    pub gyro: [f64; 3],
    pub accel: [f64; 3],
}

/// The latest picture, shared between the feed's thread and the sensor.
pub type Feed = Arc<Mutex<Option<Arc<Picture>>>>;
/// The latest depth frame (the VL53L8CX model's feed).
pub type Depth = peripherals::vl53l8cx::DepthFeed;
/// The tag held to the reader: (a count of changes, then the antenna (1 or 2) and the text, or
/// none).
pub type Nfc = Arc<Mutex<(u32, Option<(u8, String)>)>>;

/// Everything the feed carries.
#[derive(Clone)]
pub struct Feeds {
    pub picture: Feed,
    pub depth: Depth,
    pub nfc: Nfc,
    pub mic: crate::mic::Mic,
    /// The head's latest motion: orientation (w, x, y, z), angular rate, specific force.
    pub head: Arc<Mutex<Option<HeadMotion>>>,
    /// The face board's button, held.
    pub button: Arc<std::sync::atomic::AtomicBool>,
    /// What the face LEDs show, for duck-sim: a count of changes and the twelve levels.
    pub leds: Arc<Mutex<(u64, [u8; 12])>>,
}

impl Default for Feeds {
    fn default() -> Self {
        Self { picture: Arc::new(Mutex::new(None)), depth: Arc::new(Mutex::new(None)), nfc: Arc::new(Mutex::new((0, None))), mic: Arc::default(), head: Arc::default(), button: Arc::default(), leds: Arc::default() }
    }
}

const MAGIC: &[u8; 4] = b"DKCF";
const MAX_SIDE: usize = 4096;
const MAX_TEXT: usize = 400;
/// The most sound one message carries: a second at 48 kHz.
const MAX_SOUND: usize = 96_000;

/// One message's header, checked.
#[derive(Debug, PartialEq, Eq)]
pub enum Header {
    Picture { w: usize, h: usize, seq: u32, len: usize },
    Depth { len: usize },
    Nfc { antenna: u8, len: usize },
    Sound { rate: u32, len: usize },
    Head,
    Button(bool),
}

/// Parse one header, or say why it is not one.
pub fn header(h: &[u8; 16]) -> Result<Header, String> {
    let a = u16::from_le_bytes([h[4], h[5]]) as usize;
    let b = u16::from_le_bytes([h[6], h[7]]) as usize;
    let seq = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    let n = u32::from_le_bytes([h[12], h[13], h[14], h[15]]) as usize;
    match &h[..4] {
        m if m == MAGIC => {
            if a == 0 || b == 0 || a > MAX_SIDE || b > MAX_SIDE || n != a * b * 3 {
                return Err(format!("a {a}x{b} picture of {n} bytes is not RGB24"));
            }
            Ok(Header::Picture { w: a, h: b, seq, len: n })
        }
        b"DKTF" if a == 8 && b == 8 && n == 128 => Ok(Header::Depth { len: n }),
        b"DKTF" => Err(format!("a {a}x{b} depth frame of {n} bytes is not 8x8 u16")),
        b"DKNF" if a <= 2 && n <= MAX_TEXT => Ok(Header::Nfc { antenna: a as u8, len: n }),
        b"DKNF" => Err(format!("an NFC tag at antenna {a} with {n} bytes of text")),
        b"DKAF" if (4_000..=48_000).contains(&a) && b == 1 && n % 2 == 0 && n <= MAX_SOUND => Ok(Header::Sound { rate: a as u32, len: n }),
        b"DKHI" if a == 10 && n == 40 => Ok(Header::Head),
        b"DKBT" if a <= 1 && n == 0 => Ok(Header::Button(a == 1)),
        b"DKBT" => Err(format!("a button message of {a}, {n} bytes")),
        b"DKHI" => Err(format!("head motion of {a} values in {n} bytes (ten f32)")),
        b"DKAF" => Err(format!("sound at {a} Hz, {b} channels, {n} bytes (mono i16 at 4-48 kHz)")),
        m => Err(format!("not a camera feed (magic {m:02x?})")),
    }
}

/// Connect to `spec` (`tcp:HOST:PORT`, or `HOST:PORT`) and keep its latest of everything in the
/// returned feeds, reconnecting when the world restarts.
#[cfg(not(target_arch = "wasm32"))]
pub fn connect(spec: &str) -> Result<Feeds, String> {
    use std::io::Read;
    let addr = spec.strip_prefix("tcp:").unwrap_or(spec).to_string();
    if !addr.contains(':') {
        return Err(format!("--camera-feed {spec}: expected tcp:HOST:PORT"));
    }
    let feeds = Feeds::default();
    let out = feeds.clone();
    // the way back: the face LEDs, whenever they change, on whichever connection is up. The
    // connection is numbered, so a new one hears the LEDs as they are; the writer writes on a
    // clone of it with the lock released, so a reconnect never waits behind a stalled socket.
    let writer: Arc<Mutex<(u64, Option<std::net::TcpStream>)>> = Arc::default();
    {
        let (writer, leds) = (writer.clone(), feeds.leds.clone());
        std::thread::Builder::new()
            .name("camera-feed-out".into())
            .spawn(move || {
                use std::io::Write;
                let mut sent: Option<(u64, u64)> = None;
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    let (changes, levels) = *leds.lock().unwrap();
                    let (conn, s) = {
                        let w = writer.lock().unwrap();
                        if w.1.is_none() || sent == Some((w.0, changes)) {
                            continue;
                        }
                        (w.0, w.1.as_ref().and_then(|s| s.try_clone().ok()))
                    };
                    let Some(mut s) = s else { continue };
                    let mut msg = Vec::with_capacity(28);
                    msg.extend_from_slice(b"DKLS");
                    msg.extend_from_slice(&12u16.to_le_bytes());
                    msg.extend_from_slice(&0u16.to_le_bytes());
                    msg.extend_from_slice(&(changes as u32).to_le_bytes());
                    msg.extend_from_slice(&12u32.to_le_bytes());
                    msg.extend_from_slice(&levels);
                    if s.write_all(&msg).is_ok() {
                        sent = Some((conn, changes));
                    } else {
                        // a stalled or closed peer: drop this connection's writer (the reader
                        // reconnects when the peer is gone; a newer connection stays)
                        let mut w = writer.lock().unwrap();
                        if w.0 == conn {
                            w.1 = None;
                        }
                    }
                }
            })
            .map_err(|e| format!("camera feed thread: {e}"))?;
    }
    std::thread::Builder::new()
        .name("camera-feed".into())
        .spawn(move || {
            let mut said = false;
            loop {
                let Ok(mut s) = std::net::TcpStream::connect(&addr) else {
                    if !said {
                        eprintln!("[camera] waiting for the camera feed on {addr}");
                        said = true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                };
                eprintln!("[camera] the camera feed on {addr} is connected");
                said = false;
                {
                    // a write that the peer doesn't take in a second fails, and frees the writer
                    let out = s.try_clone().ok().filter(|o| o.set_write_timeout(Some(std::time::Duration::from_secs(1))).is_ok());
                    let mut w = writer.lock().unwrap();
                    *w = (w.0 + 1, out);
                }
                loop {
                    let mut h = [0u8; 16];
                    if s.read_exact(&mut h).is_err() {
                        break;
                    }
                    let msg = match header(&h) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("[camera] {addr}: {e}; dropping the connection");
                            break;
                        }
                    };
                    let len = match msg {
                        Header::Picture { len, .. } | Header::Depth { len } | Header::Nfc { len, .. } | Header::Sound { len, .. } => len,
                        Header::Head => 40,
                        Header::Button(_) => 0,
                    };
                    let mut body = vec![0u8; len];
                    if s.read_exact(&mut body).is_err() {
                        break;
                    }
                    match msg {
                        Header::Picture { w, h, seq, .. } => *out.picture.lock().unwrap() = Some(Arc::new(Picture { w, h, rgb: body, seq })),
                        Header::Depth { .. } => {
                            let mm: [u16; 64] = std::array::from_fn(|i| u16::from_le_bytes([body[2 * i], body[2 * i + 1]]));
                            *out.depth.lock().unwrap() = Some(mm);
                        }
                        Header::Nfc { antenna, .. } => {
                            let text = String::from_utf8_lossy(&body).into_owned();
                            let mut g = out.nfc.lock().unwrap();
                            g.0 = g.0.wrapping_add(1);
                            g.1 = (antenna != 0).then_some((antenna, text));
                        }
                        Header::Button(pressed) => out.button.store(pressed, std::sync::atomic::Ordering::Relaxed),
                        Header::Head => {
                            let f: [f64; 10] = std::array::from_fn(|i| f64::from(f32::from_le_bytes(body[4 * i..4 * i + 4].try_into().unwrap())));
                            *out.head.lock().unwrap() = Some(HeadMotion { quat: [f[0], f[1], f[2], f[3]], gyro: [f[4], f[5], f[6]], accel: [f[7], f[8], f[9]] });
                        }
                        Header::Sound { rate, .. } => {
                            let samples: Vec<i16> = body.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                            out.mic.lock().unwrap().push(rate, &samples);
                        }
                    }
                }
                eprintln!("[camera] the camera feed on {addr} closed");
            }
        })
        .map_err(|e| format!("camera feed thread: {e}"))?;
    Ok(feeds)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The face LEDs go back to the world on each change, and a new connection hears them as they
    /// are; a peer that stopped reading doesn't keep the next connection from getting them.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_leds_go_back_on_each_change_and_to_a_new_connection() {
        use std::io::Read;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let feeds = connect(&server.local_addr().unwrap().to_string()).unwrap();
        let read_leds = |s: &mut std::net::TcpStream| {
            let mut m = [0u8; 28];
            s.read_exact(&mut m).unwrap();
            assert_eq!(&m[..4], b"DKLS");
            (u32::from_le_bytes(m[8..12].try_into().unwrap()), m[16..28].to_vec())
        };
        let (mut a, _) = server.accept().unwrap();
        a.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        *feeds.leds.lock().unwrap() = (1, [1; 12]);
        assert_eq!(read_leds(&mut a), (1, vec![1; 12]));
        *feeds.leds.lock().unwrap() = (2, [255; 12]);
        assert_eq!(read_leds(&mut a), (2, vec![255; 12]), "the second change goes too");
        // the world goes away: the next connection hears the LEDs as they are now
        drop(a);
        let (mut b, _) = server.accept().unwrap();
        b.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        *feeds.leds.lock().unwrap() = (3, [7; 12]);
        assert_eq!(read_leds(&mut b), (3, vec![7; 12]));
    }

    #[test]
    fn header_is_checked() {
        let mut h = [0u8; 16];
        h[..4].copy_from_slice(MAGIC);
        h[4..6].copy_from_slice(&4u16.to_le_bytes());
        h[6..8].copy_from_slice(&2u16.to_le_bytes());
        h[8..12].copy_from_slice(&7u32.to_le_bytes());
        h[12..16].copy_from_slice(&24u32.to_le_bytes());
        assert_eq!(header(&h), Ok(Header::Picture { w: 4, h: 2, seq: 7, len: 24 }));
        h[12..16].copy_from_slice(&23u32.to_le_bytes());
        assert!(header(&h).is_err());
        h[0] = b'X';
        assert!(header(&h).is_err());
        let mut d = [0u8; 16];
        d[..4].copy_from_slice(b"DKTF");
        d[4] = 8;
        d[6] = 8;
        d[12] = 128;
        assert_eq!(header(&d), Ok(Header::Depth { len: 128 }));
        d[12] = 64;
        assert!(header(&d).is_err());
        let mut t = [0u8; 16];
        t[..4].copy_from_slice(b"DKNF");
        t[4] = 1;
        t[12] = 9;
        assert_eq!(header(&t), Ok(Header::Nfc { antenna: 1, len: 9 }));
        t[4] = 3;
        assert!(header(&t).is_err());
        let mut a = [0u8; 16];
        a[..4].copy_from_slice(b"DKAF");
        a[4..6].copy_from_slice(&16_000u16.to_le_bytes());
        a[6] = 1;
        a[12..16].copy_from_slice(&640u32.to_le_bytes());
        assert_eq!(header(&a), Ok(Header::Sound { rate: 16_000, len: 640 }));
        a[12] = 1; // an odd byte count is not i16 samples
        assert!(header(&a).is_err());
    }
}
