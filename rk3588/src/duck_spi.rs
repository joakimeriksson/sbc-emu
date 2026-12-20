//! The Microduck beta board's SPI devices, as Pollen's device tree wires them on the RK3566 and
//! their daemons open them through spidev:
//!
//! - SPI1 (`spi@fe620000`), chip select 0: the ST25R100 NFC reader (`nfc_reader`,
//!   `/dev/spidev1.0`, 5 MHz), which `nfcd` polls for tags at the beak (RFO1) and the head (RFO2);
//! - SPI3 (`spi@fe640000`), chip select 0: the VL53L8CX time-of-flight sensor (`tof_spi`,
//!   `/dev/spidev3.0`, 8 MHz), which `tofd` brings up with ST's driver and ranges 8x8 at 15 Hz.
//!
//! Both controllers are sbc-emu's Rockchip SPI model (`spi::Spi`, PIO). Two differences from
//! Pollen's tree, neither visible to the daemons: the NFC reader's chip select is the
//! controller's own rather than GPIO3_A1, and its interrupt and reset pins are not wired (this
//! machine has no GPIO banks; `nfcd` polls the chip's status registers and resets it with a
//! command, and the image holds the reset pin low with a hog anyway).
//!
//! The world comes in through the camera feed (`camera_feed::Feeds`): the depth frames go straight
//! to the ToF model; an NFC tag the feed holds up is put in front of the reader the next time the
//! machine touches SPI1.
use crate::camera_feed::{Depth, Nfc};
use crate::spi::{BusDevice, OfNode, Spi};
use peripherals::st25r100::{text_record, Antenna, St25r100, Tag};
use peripherals::vl53l8cx::Vl53l8cx;

pub const SPI1: u64 = 0xfe62_0000;
pub const SPI1_IRQ: usize = 32 + 0x68;
pub const SPI3: u64 = 0xfe64_0000;
pub const SPI3_IRQ: usize = 32 + 0x6a;

impl BusDevice for St25r100 {
    fn of_node(&self) -> OfNode {
        OfNode { name: "spidev", compatible: "rockchip,spidev", max_hz: 5_000_000, clock_hz: None }
    }
}

impl BusDevice for Vl53l8cx {
    fn of_node(&self) -> OfNode {
        OfNode { name: "spidev", compatible: "rockchip,spidev", max_hz: 8_000_000, clock_hz: None }
    }
}

pub struct DuckSpi {
    pub nfc: Spi,
    pub tof: Spi,
    /// virtual time (ns), set by the machine before each access
    pub now: u64,
    tags: Option<Nfc>,
    /// the tag change last put in front of the reader
    tag_seen: u32,
}

impl DuckSpi {
    pub fn new(depth: Option<Depth>, tags: Option<Nfc>) -> Self {
        let mut nfc = Spi::default();
        nfc.devices[0] = Some(Box::new(St25r100::new()));
        let mut tof = Spi::default();
        tof.devices[0] = Some(Box::new(Vl53l8cx::new(depth)));
        Self { nfc, tof, now: 0, tags, tag_seen: 0 }
    }

    pub fn contains(addr: u64) -> bool {
        (SPI1..SPI1 + crate::spi::SIZE).contains(&addr) || (SPI3..SPI3 + crate::spi::SIZE).contains(&addr)
    }

    /// The controller holding `addr` and its offset, with the world's tag brought up to date
    /// first when it is the reader's.
    fn at(&mut self, addr: u64) -> (&mut Spi, u64) {
        if (SPI1..SPI1 + crate::spi::SIZE).contains(&addr) {
            self.sync_tag();
            self.nfc.now_ns = self.now;
            (&mut self.nfc, addr - SPI1)
        } else {
            self.tof.now_ns = self.now;
            (&mut self.tof, addr - SPI3)
        }
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        let (spi, off) = self.at(addr);
        spi.read(off & !3)
    }

    pub fn write(&mut self, addr: u64, v: u32) {
        let (spi, off) = self.at(addr);
        spi.write(off & !3, v);
        // the controller's own chip selects: active while their SER bit is set
        let active = (spi.ser() & 3) as u8;
        spi.set_selected(active);
    }

    pub fn lines(&self) -> [(usize, bool); 2] {
        [(SPI1_IRQ, self.nfc.irq()), (SPI3_IRQ, self.tof.irq())]
    }

    fn sync_tag(&mut self) {
        let Some(tags) = self.tags.as_ref() else { return };
        let (seq, tag) = tags.lock().unwrap().clone();
        if seq == self.tag_seen {
            return;
        }
        self.tag_seen = seq;
        let tag = tag.and_then(|(antenna, text)| {
            // an NTAG215's UID: NXP's manufacturer byte and six bytes of the text's hash
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in text.bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
            let uid = [0x04, h as u8, (h >> 8) as u8, (h >> 16) as u8, (h >> 24) as u8, (h >> 32) as u8, (h >> 40) as u8];
            match Tag::ntag215(uid, &text_record(&text)) {
                Ok(t) => Some(t.on(if antenna == 1 { Antenna::Rfo1 } else { Antenna::Rfo2 })),
                Err(e) => {
                    eprintln!("[nfc] the tag \"{text}\" does not fit an NTAG215: {e}");
                    None
                }
            }
        });
        if let Some(reader) = self.nfc.devices[0].as_mut().and_then(|d| d.as_any_mut()).and_then(|a| a.downcast_mut::<St25r100>()) {
            reader.present(tag);
        }
    }

}

impl emu_core::snap::Snap for DuckSpi {
    fn save(&self, w: &mut emu_core::snap::W) {
        self.nfc.save(w);
        self.tof.save(w);
        w.u32(self.tag_seen);
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        self.nfc.load(r)?;
        self.tof.load(r)?;
        self.tag_seen = r.u32()?;
        Ok(())
    }
}
