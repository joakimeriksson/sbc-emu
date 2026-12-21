//! The WuQi WQ9201S (the WL6201S module on Pollen's Microduck face board) as its Linux driver,
//! `wq_wlan` 2.2.3.94 (WuQi's HIF/HTC and BMI layers over RivieraWaves' FullMAC "rwnx"), drives
//! it over SDIO. The card side is inferred from what the host expects: the firmware is
//! binary-only. What is modelled, in the order the host meets it:
//!
//! - **the SDIO card**: seven functions, each with its own CIS ID and class (1 = DTOP 0x0297/
//!   0x5348, 2 = WLAN data 0x0298/0x5349 class 7, 3 = WLAN messages 0x0299/0x534a class 2), and
//!   WuQi's registers in function 0 (0x17, 0xd8, 0xe7, 0xe9/0xea, 0xec ROM version 1.1, the
//!   0xf0-0xff power and interrupt handshakes);
//! - **the boot ROM**: the DTOP image in 4 KiB "WQFW" bulks on function 1, then DTOP "boots";
//! - **ADMA**: fixed-address CMD53 FIFOs per function, where the address is a byte count, and a
//!   256-byte status block (at 0x1f000) of per-function RX counters and TX credits; the
//!   functions interrupt while they hold unread data;
//! - **BMI** (vqid 7 on function 1): chip info, the OEM, coexistence, Bluetooth, PHY and Wi-Fi
//!   downloads (accepted and counted, not run), the start commands;
//! - **the Wi-Fi firmware**: HTC messages on function 3 (every request acknowledged, then its
//!   confirmation), a FullMAC station: version and capabilities, interfaces, scans, connect
//!   (auth and association run here, against `sbc_net`'s `VirtualAp`, WPA2-PSK included: the
//!   host runs the four-way handshake as EAPOL data), keys, disconnect, the RSSI polls;
//! - **data**: the host's 802.3 frames (one per HTC packet, or WuQi's small-packet bundles) to
//!   the access point and its network (`sbc_net::net::VirtualNet`: DHCP, DNS, NAT), and the
//!   network's frames back as RX packets.
use crate::sdio::SdioFunctions;
use sbc_net::net::VirtualNet;
use sbc_net::wifi::{data_to_eth, ApConfig, VirtualAp};
use std::collections::VecDeque;

/// Each function's (vendor, device, class).
const IDS: [(u16, u16, u8); 7] = [
    (0x0297, 0x5348, 0x00),
    (0x0298, 0x5349, 0x07),
    (0x0299, 0x534a, 0x02),
    (0x0297, 0x0004, 0x00),
    (0x0297, 0x0005, 0x00),
    (0x0297, 0x0006, 0x00),
    (0x0297, 0x0007, 0x00),
];

// WuQi's function-0 registers
const REG_RCV2: u8 = 0xe7;
const REG_ACCU_LEN_INT: u8 = 0xe9;
const REG_BUF_AVAIL_INT: u8 = 0xea;
const REG_ROM_VER: u8 = 0xec;
const REG_CFG_MODE: u8 = 0xd8;
const REG_SUSPEND_INT: u8 = 0xf0;
const REG_RESUME_INT: u8 = 0xf1;
const REG_RESUME_ACK_CLR: u8 = 0xf3;
const REG_RESUME_ACK: u8 = 0xf5;
const REG_BUF_AVAIL_SET: u8 = 0xf7;
const REG_FW: u8 = 0xf8;
const REG_BUF_AVAIL_CLR: u8 = 0xf9;
const REG_ACCU_LEN_SET: u8 = 0xfa;
const REG_ACCU_LEN_CLR: u8 = 0xff;
/// ROM 1.1: the firmware files `*_1_1_*`.
const ROM_VERSION: u8 = 0x11;
/// The status block is read from each function at 0x1f000; TX credits are plain counts.
const CFG_MODE: u8 = 0x01;
// REG_FW bits
const FW_DTOP_RUNNING: u8 = 1 << 0;
const FW_WIFI_RUNNING: u8 = 1 << 1;
const FW_DTOP_READY: u8 = 1 << 3;

const INFO_ADDR: u32 = 0x1f000;
/// The packets committed to one RX burst at most (the host's limit is 128 KiB).
const RX_BURST_MAX: usize = 64 << 10;
/// TX credit per function (a constant: the host sends data only at its best credit yet).
const TX_CREDIT: u32 = 32;

// BMI
const BMI_MAGIC_REQ: u32 = 0x474d_5157; // "WQMG", little endian
const BMI_MAGIC_REPLY: u32 = 0x7771_5751; // "wqWQ", big endian
const BMI_GET_SYS_STATE: u8 = 0x02;
const BMI_SET_FW_INFO: u8 = 0x03;
const BMI_DNLD_FW: u8 = 0xa0;
const BMI_FINISH_LOAD: u8 = 0x06;
const BMI_GET_CHIP_INFO: u8 = 0x07;
const BMI_START_DTOP_SYS: u8 = 0x21;
const BMI_START_WIFI_SYS: u8 = 0xa2;
const BMI_START_BT_SYS: u8 = 0xa3;
const BMI_UNLOAD_WIFI: u8 = 0xb1;
// BMI run state
const RUN_DTOP: u32 = 1 << 1;
const RUN_WIFI: u32 = 1 << 2;
const RUN_BT: u32 = 1 << 3;
const RUN_BOOT_CFG: u32 = 1 << 4;

// HTC
const HTC_CMD: u32 = 1;
const HTC_EVT: u32 = 2;
const HTC_PKT: u32 = 3;
const QID_MSG: u32 = 4;
const EVT_MSG_ACK: u32 = 5;
const EVT_MSG: u32 = 6;
const EVT_FWREADY: u32 = 8;
const EVT_MGMT_CFM: u32 = 14;
const EVT_EAPOL_M4_TX_STATUS: u32 = 16;
/// The host's task id, as the destination of what the firmware sends.
const TASK_HOST: u16 = 31;

// RWNX messages (task << 10 | index)
const MM_RESET_REQ: u16 = 0x0000;
const MM_START_REQ: u16 = 0x0002;
const MM_VERSION_REQ: u16 = 0x0004;
const MM_ADD_IF_REQ: u16 = 0x0006;
const MM_REMOVE_IF_REQ: u16 = 0x0008;
const MM_KEY_ADD_REQ: u16 = 0x0024;
const MM_KEY_DEL_REQ: u16 = 0x0026;
const MM_SET_IP_REQ: u16 = 0x006d;
const MM_INFO_NOTIFY_REQ: u16 = 0x006f;
const MM_VERSION_EXT_REQ: u16 = 0x007c;
const SCANU_START_REQ: u16 = 0x1000;
const SCANU_START_CFM: u16 = 0x1001;
const SCANU_RESULT_IND: u16 = 0x1004;
const SCANU_ABORT_REQ: u16 = 0x1007;
const ME_CONFIG_REQ: u16 = 0x1400;
const ME_CHAN_CONFIG_REQ: u16 = 0x1402;
const ME_SET_CONTROL_PORT_REQ: u16 = 0x1404;
const ME_SET_PS_MODE_REQ: u16 = 0x1413;
const ME_TX_CREDIT_SIZE_REQ: u16 = 0x1419;
const ME_SET_BUS_PWR_STATE_REQ: u16 = 0x141b;
const SM_CONNECT_REQ: u16 = 0x1800;
const SM_CONNECT_IND: u16 = 0x1802;
const SM_DISCONNECT_REQ: u16 = 0x1803;
const SM_DISCONNECT_IND: u16 = 0x1805;
/// Requests that are sent without waiting for a confirmation: acknowledged only.
const NONBLOCK: &[u16] = &[
    0x002e, // MM_SET_POWER
    0x0056, // MM_CFG_RSSI
    0x0080, // MM_INI_CONF
    0x0083, // MM_CHAN_PWR_INFO
    0x0084, // MM_REG_DM_CODE
    0x1421, // ME_SET_SECURE_PARAM
    0x1423, // ME_SET_REKEY_DATA
];
/// Each task's handler table size in the driver: a confirmation outside it would be read out
/// of bounds.
fn handler_slots(task: u16) -> u16 {
    match task {
        0 => 137, // MM
        1 => 15,  // DBG
        4 => 9,   // SCANU
        5 => 47,  // ME
        6 => 12,  // SM
        20 => 50, // HML
        _ => 0,
    }
}

fn le16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}
fn le32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// One function's RX FIFO: packets waiting, the ones committed to the host (counted in the
/// status block), and the counters.
#[derive(Default)]
struct RxFifo {
    waiting: VecDeque<Vec<u8>>,
    committed: VecDeque<u8>,
    accu: u32,
    bus: u32,
}

impl RxFifo {
    fn push(&mut self, packet: Vec<u8>) {
        self.waiting.push_back(packet);
        self.commit();
    }
    /// Whole packets into the committed bytes, up to a burst's worth.
    fn commit(&mut self) {
        while let Some(p) = self.waiting.front() {
            if !self.committed.is_empty() && self.committed.len() + p.len() > RX_BURST_MAX {
                break;
            }
            let p = self.waiting.pop_front().unwrap();
            self.accu = self.accu.wrapping_add(p.len() as u32);
            self.committed.extend(p);
        }
    }
    fn unread(&self) -> bool {
        self.accu != self.bus
    }
}

#[derive(Clone, Copy)]
struct Vif {
    mac: [u8; 6],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Link {
    Idle,
    Authenticating(u8),
    Associating(u8),
    Connected(u8),
}

struct Scan {
    vif: u8,
    due_ns: u64,
    /// Probe responses heard, to report as results.
    heard: Vec<Vec<u8>>,
    probed: bool,
}

#[derive(Default)]
pub struct Stats {
    pub boot_bytes: u32,
    pub bmi: u32,
    pub downloaded: u32,
    pub messages: u64,
    pub scans: u64,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub unknown: Vec<u16>,
}

pub struct Wq9201s {
    // the card
    fw_status: u8,
    resume_ack: u8,
    accu_int: u8,
    buf_int: u8,
    rcv2: u8,
    boot_bytes: u32,
    rx: [RxFifo; 3],
    // BMI
    run_state: u32,
    load_sys: u8,
    // the Wi-Fi firmware
    seq: [u16; 5],
    vifs: [Option<Vif>; 4],
    link: Link,
    /// The association request's IEs (for the connect indication) and the station's address.
    connect_ies: Vec<u8>,
    connect_fail: Option<(u8, u64)>,
    scans: Vec<Scan>,
    key_idx: u8,
    ip: Option<[u8; 4]>,
    /// The chip's own address (the version extension reports it).
    pub mac: [u8; 6],
    pub ap: Option<VirtualAp>,
    pub net: Option<VirtualNet>,
    now_ns: u64,
    pub log: bool,
    pub stats: Stats,
}

impl Wq9201s {
    /// A chip whose Wi-Fi address is `mac`, with no access point in range.
    pub fn new(mac: [u8; 6]) -> Self {
        Wq9201s {
            fw_status: FW_DTOP_READY,
            resume_ack: 0,
            accu_int: 0,
            buf_int: 0,
            rcv2: 0,
            boot_bytes: 0,
            rx: Default::default(),
            run_state: 0,
            load_sys: 0,
            seq: [0; 5],
            vifs: [None; 4],
            link: Link::Idle,
            connect_ies: Vec::new(),
            connect_fail: None,
            scans: Vec::new(),
            key_idx: 0,
            ip: None,
            mac,
            ap: None,
            net: None,
            now_ns: 0,
            log: std::env::var_os("SBC_WIFI_LOG").is_some(),
            stats: Stats::default(),
        }
    }

    /// An access point in range for `cfg`, with `net` behind it.
    pub fn attach_ap(&mut self, cfg: ApConfig, net: VirtualNet) {
        self.ap = Some(VirtualAp::new(cfg, self.log));
        self.net = Some(net);
    }

    fn now_us(&self) -> u64 {
        self.now_ns / 1000
    }

    fn ap_freq(&self) -> Option<u16> {
        let ch = self.ap.as_ref()?.cfg.channel as u16;
        Some(if ch == 14 { 2484 } else { 2407 + 5 * ch })
    }

    // ----- ADMA -----

    fn info(&self) -> [u8; 256] {
        let mut b = [0u8; 256];
        for (i, f) in self.rx.iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&f.accu.to_le_bytes());
            b[0x1c + 4 * i..0x1c + 4 * i + 4].copy_from_slice(&f.bus.to_le_bytes());
            b[0x38 + 4 * i..0x38 + 4 * i + 4].copy_from_slice(&TX_CREDIT.to_le_bytes());
        }
        b
    }

    /// The boot ROM's bulk: "WQFW", the image length, its start, this chunk's length, the data.
    fn boot_bulk(&mut self, data: &[u8]) {
        if data.len() < 16 || u32::from_be_bytes([data[0], data[1], data[2], data[3]]) != 0x5751_4657 {
            return;
        }
        let total = le32(data, 4);
        self.boot_bytes += le32(data, 12);
        self.stats.boot_bytes = self.boot_bytes;
        if self.boot_bytes >= total {
            self.fw_status = FW_DTOP_RUNNING;
            if self.log {
                eprintln!("[wifi] DTOP booted ({} bytes)", self.boot_bytes);
            }
        }
    }

    /// A TX burst: `{le32 len, le32 vqid, payload[len - 4]}` records, `addr` = the sum of `len`.
    fn tx_burst(&mut self, func: u8, addr: u32, data: &[u8]) {
        let (mut pos, mut sum) = (0usize, 0u32);
        while sum < addr && pos + 8 <= data.len() {
            let len = le32(data, pos);
            let vqid = le32(data, pos + 4);
            // `len` counts the vqid word and the payload (so 4 is an empty payload). It is the
            // guest's: checked, since on wasm32 `pos + 4 + len` could wrap past the bounds check
            let end = match (pos + 4).checked_add(len as usize) {
                Some(end) if len >= 4 && end <= data.len() => end,
                _ => break,
            };
            let payload = &data[pos + 8..end];
            match (func, vqid) {
                (1, 7) => self.bmi(payload),
                (2 | 3, _) => self.hif_in(payload),
                _ => {}
            }
            pos = end;
            sum = sum.saturating_add(len);
        }
    }

    // ----- BMI -----

    fn bmi(&mut self, p: &[u8]) {
        if p.len() < 20 || le32(p, 4) != BMI_MAGIC_REQ {
            return;
        }
        self.stats.bmi += 1;
        let cmd = p[8];
        let size = le32(p, 12) as usize;
        let data = p.get(20..20 + size).unwrap_or(&[]);
        let mut reply = Vec::new();
        match cmd {
            BMI_GET_CHIP_INFO => {
                reply.extend_from_slice(&0x4366u16.to_le_bytes()); // module id
                reply.extend_from_slice(&0x0102u16.to_le_bytes()); // PHY version
                reply.extend_from_slice(&self.mac);
                let mut bt = self.mac;
                bt[5] ^= 1;
                reply.extend_from_slice(&bt);
                reply.extend_from_slice(&0x0001_0001u32.to_le_bytes()); // ROM 1.1
                reply.extend_from_slice(&[0; 12]);
            }
            BMI_GET_SYS_STATE => reply.extend_from_slice(&self.run_state.to_le_bytes()),
            BMI_SET_FW_INFO => self.load_sys = data.first().copied().unwrap_or(0),
            BMI_DNLD_FW => self.stats.downloaded += size as u32,
            BMI_FINISH_LOAD if self.load_sys == 4 => self.run_state |= RUN_BOOT_CFG,
            BMI_START_DTOP_SYS => self.run_state |= RUN_DTOP,
            BMI_START_BT_SYS => self.run_state |= RUN_BT,
            BMI_START_WIFI_SYS => self.run_state |= RUN_WIFI,
            BMI_UNLOAD_WIFI => {
                self.run_state &= !RUN_WIFI;
                self.fw_status &= !FW_WIFI_RUNNING;
            }
            _ => {}
        }
        let mut r = Vec::with_capacity(24 + reply.len());
        r.extend_from_slice(&BMI_MAGIC_REPLY.to_be_bytes());
        r.extend_from_slice(&(cmd as u16).to_be_bytes());
        r.extend_from_slice(&((16 + reply.len()) as u16).to_be_bytes());
        r.extend_from_slice(&BMI_MAGIC_REQ.to_le_bytes());
        r.extend_from_slice(&[cmd, 0, 0, 0]);
        r.extend_from_slice(&(reply.len() as u32).to_le_bytes());
        r.extend_from_slice(&[0, 0, 0, 0]); // status OK
        r.extend_from_slice(&reply);
        self.rx[0].push(r);
        if cmd == BMI_START_WIFI_SYS {
            // the Wi-Fi firmware is up: it says so
            self.fw_status |= FW_WIFI_RUNNING;
            self.event(EVT_FWREADY, &[0, 0, TASK_HOST as u8, 0, 0, 0, 0, 0]);
            if self.log {
                eprintln!("[wifi] firmware ready ({} BMI exchanges, {} bytes downloaded)", self.stats.bmi, self.stats.downloaded);
            }
        }
    }

    // ----- HTC -----

    fn htc(&mut self, typ: u32, qid: u32, u: u32, payload: &[u8]) -> Vec<u8> {
        let padded = (payload.len() + 3) & !3;
        let dwords = ((24 + padded + 4) / 4) as u32;
        let s = &mut self.seq[qid as usize];
        *s = s.wrapping_add(1);
        let mut p = Vec::with_capacity(28 + padded);
        p.extend_from_slice(&(0x33 | qid << 11 | dwords << 14).to_le_bytes());
        p.extend_from_slice(&(typ | (*s as u32) << 16).to_le_bytes());
        p.extend_from_slice(&u.to_le_bytes());
        p.extend_from_slice(&[0; 8]);
        p.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        p.extend_from_slice(payload);
        p.resize(24 + padded + 4, 0);
        p
    }

    /// An event on the message function (3).
    fn event(&mut self, evt: u32, payload: &[u8]) {
        let p = self.htc(HTC_EVT, QID_MSG, evt, payload);
        self.rx[2].push(p);
    }

    /// An RWNX message (`evt` MSG or MSG_ACK) with id `id`.
    fn msg(&mut self, evt: u32, id: u16, param: &[u8]) {
        let mut p = Vec::with_capacity(8 + param.len());
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&TASK_HOST.to_le_bytes());
        p.extend_from_slice(&((id >> 10) << 8).to_le_bytes());
        p.extend_from_slice(&(param.len() as u16).to_le_bytes());
        p.extend_from_slice(param);
        self.event(evt, &p);
    }
    fn cfm(&mut self, id: u16, param: &[u8]) {
        self.msg(EVT_MSG, id, param);
    }

    /// A HIF+HTC packet from the host.
    fn hif_in(&mut self, p: &[u8]) {
        if p.len() < 24 || p[0] != 0x33 {
            return;
        }
        let typ = le32(p, 4) & 3;
        let len = le32(p, 20) as usize;
        let Some(payload) = p.get(24..24 + len) else { return };
        match typ {
            HTC_CMD => self.message(payload),
            HTC_PKT => self.tx_packet(payload),
            _ => {}
        }
    }

    // ----- the Wi-Fi firmware -----

    fn message(&mut self, m: &[u8]) {
        if m.len() < 8 {
            return;
        }
        self.stats.messages += 1;
        let id = le16(m, 0);
        let plen = le16(m, 6) as usize;
        let param = m.get(8..8 + plen).unwrap_or(&m[8..]).to_vec();
        let param = &param[..];
        if self.log {
            eprintln!("[wifi] host -> fw {id:#06x} ({plen} bytes)");
        }
        self.msg(EVT_MSG_ACK, id, &[]);
        match id {
            MM_RESET_REQ => {
                self.vifs = [None; 4];
                self.drop_link();
                self.cfm(id + 1, &[]);
            }
            MM_VERSION_REQ => {
                let mut v = Vec::with_capacity(36);
                v.extend_from_slice(&0x0604_0000u32.to_le_bytes()); // LMAC 6.4.0.0
                v.extend_from_slice(&0u32.to_le_bytes()); // MAC HW 1
                v.extend_from_slice(&0u32.to_le_bytes()); // MAC HW 2
                v.extend_from_slice(&0x0002_0100u32.to_le_bytes()); // PHY 1: RF mode 2, 1 SS, 20 MHz
                v.extend_from_slice(&0x0100_0000u32.to_le_bytes()); // PHY 2
                v.extend_from_slice(&0x0000_8601u32.to_le_bytes()); // BCN | AMPDU | AMSDU | UMAC
                v.extend_from_slice(&10u16.to_le_bytes()); // stations
                v.push(4); // interfaces
                v.extend_from_slice(b"SE");
                v.extend_from_slice(&[1, 0, 7, 0x01]); // 1 SS, MCS 7, 2.4 GHz
                v.resize(36, 0);
                self.cfm(id + 1, &v);
            }
            MM_VERSION_EXT_REQ => {
                let mut v = vec![0x69];
                v.extend_from_slice(&self.mac);
                v.resize(23, 0);
                self.cfm(id + 1, &v);
            }
            ME_TX_CREDIT_SIZE_REQ => self.cfm(id + 1, &[32]),
            MM_ADD_IF_REQ => {
                let mut mac = [0u8; 6];
                mac.copy_from_slice(param.get(2..8).unwrap_or(&[0; 6]));
                match self.vifs.iter().position(|v| v.is_none()) {
                    Some(i) => {
                        self.vifs[i] = Some(Vif { mac });
                        self.cfm(id + 1, &[0, i as u8]);
                    }
                    None => self.cfm(id + 1, &[1, 0]),
                }
            }
            MM_REMOVE_IF_REQ => {
                let i = param.first().copied().unwrap_or(0xff);
                if matches!(self.link, Link::Connected(v) | Link::Authenticating(v) | Link::Associating(v) if v == i) {
                    self.drop_link();
                }
                if let Some(slot) = self.vifs.get_mut(i as usize) {
                    *slot = None;
                }
                self.cfm(id + 1, &[]);
            }
            MM_KEY_ADD_REQ => {
                self.key_idx = self.key_idx.wrapping_add(1);
                let k = self.key_idx;
                self.cfm(id + 1, &[0, k]);
            }
            MM_SET_IP_REQ => {
                if param.len() >= 5 {
                    self.ip = Some([param[1], param[2], param[3], param[4]]);
                }
                self.cfm(id + 1, &[]);
            }
            MM_INFO_NOTIFY_REQ => {
                let (set, vif, kind) = (param.first().copied().unwrap_or(1), param.get(1).copied().unwrap_or(0), param.get(2).copied().unwrap_or(0));
                if set == 0 {
                    // a query: GET_RSSI (1) answers the signal
                    let rssi = if kind == 1 { -40i8 as u8 } else { 0 };
                    self.cfm(id + 1, &[0, vif, kind, (kind == 1) as u8, rssi]);
                } else {
                    self.cfm(id + 1, &[]);
                }
            }
            SCANU_START_REQ => self.scan_start(param),
            SCANU_ABORT_REQ => {
                let vif = param.first().copied().unwrap_or(0);
                if let Some(s) = self.scans.iter_mut().find(|s| s.vif == vif) {
                    s.due_ns = self.now_ns;
                }
            }
            SM_CONNECT_REQ => self.connect(param),
            SM_DISCONNECT_REQ => {
                let vif = param.get(2).copied().unwrap_or(0);
                self.cfm(id + 1, &[]);
                if self.link == Link::Connected(vif) {
                    let reason = le16(param, 0);
                    self.drop_link();
                    let mut ind = reason.to_le_bytes().to_vec();
                    ind.extend_from_slice(&[vif, 0]);
                    self.cfm(SM_DISCONNECT_IND, &ind);
                }
            }
            MM_START_REQ | MM_KEY_DEL_REQ | ME_CONFIG_REQ | ME_CHAN_CONFIG_REQ | ME_SET_CONTROL_PORT_REQ | ME_SET_PS_MODE_REQ
            | ME_SET_BUS_PWR_STATE_REQ => self.cfm(id + 1, &[]),
            _ if NONBLOCK.contains(&id) => {}
            _ => {
                if !self.stats.unknown.contains(&id) && self.stats.unknown.len() < 32 {
                    self.stats.unknown.push(id);
                }
                // an even request id is usually answered as id + 1: a confirmation with nothing
                // in it unblocks a waiting host
                let (task, index) = (id >> 10, id & 0x3ff);
                if id & 1 == 0 && index + 1 < handler_slots(task) {
                    self.cfm(id + 1, &[]);
                }
            }
        }
    }

    /// The link to the access point goes, without a word to the host (the caller says what it
    /// must).
    fn drop_link(&mut self) {
        if let (Some(ap), Link::Connected(v) | Link::Authenticating(v) | Link::Associating(v)) = (self.ap.as_mut(), self.link) {
            let mac = self.vifs[v as usize].map(|x| x.mac).unwrap_or(self.mac);
            let bssid = ap.cfg.bssid;
            let mut f = mgmt_header(12, &bssid, &mac, &bssid);
            f.extend_from_slice(&3u16.to_le_bytes()); // deauthenticated: leaving
            let now = self.now_ns / 1000;
            ap.on_station_tx(&f, now);
        }
        self.link = Link::Idle;
    }

    fn scan_start(&mut self, p: &[u8]) {
        self.stats.scans += 1;
        let vif = p.get(330).copied().unwrap_or(0);
        let chan_cnt = p.get(331).copied().unwrap_or(0) as usize;
        let ssid_cnt = p.get(332).copied().unwrap_or(0) as usize;
        let freq = self.ap_freq();
        let on_channel = (0..chan_cnt.min(42)).any(|i| Some(le16(p, 6 * i)) == freq);
        let ssid_ok = ssid_cnt == 0
            || (0..ssid_cnt.min(2)).any(|i| {
                let at = 252 + 33 * i;
                let len = p.get(at).copied().unwrap_or(0) as usize;
                len == 0 || self.ap.as_ref().is_some_and(|ap| p.get(at + 1..at + 1 + len) == Some(ap.cfg.ssid.as_bytes()))
            });
        let mut scan = Scan { vif, due_ns: self.now_ns + 120_000_000, heard: Vec::new(), probed: false };
        if on_channel && ssid_ok {
            let mac = self.vifs.get(vif as usize).copied().flatten().map(|v| v.mac).unwrap_or(self.mac);
            let mut f = mgmt_header(4, &[0xff; 6], &mac, &[0xff; 6]);
            f.extend_from_slice(&[0, 0, 1, 4, 0x82, 0x84, 0x8b, 0x96]); // wildcard SSID, rates
            let now = self.now_us();
            if let Some(ap) = self.ap.as_mut() {
                ap.on_station_tx(&f, now);
                scan.probed = true;
            }
        }
        self.scans.push(scan);
    }

    fn scan_done(&mut self, scan: Scan) {
        let freq = self.ap_freq().unwrap_or(2437);
        let mut seen = 0u8;
        for frame in scan.heard.iter().take(1) {
            let mut r = Vec::with_capacity(12 + frame.len());
            r.extend_from_slice(&(frame.len() as u16).to_le_bytes());
            r.extend_from_slice(&frame[0..2]);
            r.extend_from_slice(&freq.to_le_bytes());
            r.extend_from_slice(&[0, 0xff, scan.vif, -40i8 as u8, 0, 0]);
            r.extend_from_slice(frame);
            self.cfm(SCANU_RESULT_IND, &r);
            seen += 1;
        }
        self.cfm(SCANU_START_CFM, &[scan.vif, 0, seen]);
    }

    fn connect(&mut self, p: &[u8]) {
        let ssid_len = (p.first().copied().unwrap_or(0) as usize).min(32);
        let ssid = p.get(1..1 + ssid_len).unwrap_or(&[]).to_vec();
        let vif = p.get(59).copied().unwrap_or(0);
        let ie_len = le16(p, 60) as usize;
        let ies = p.get(64..64 + ie_len).unwrap_or(&[]).to_vec();
        self.cfm(SM_CONNECT_REQ + 1, &[0]);
        let mac = self.vifs.get(vif as usize).copied().flatten().map(|v| v.mac);
        let ours = self.ap.as_ref().is_some_and(|ap| ap.cfg.ssid.as_bytes() == ssid.as_slice());
        let (Some(mac), true) = (mac, ours) else {
            self.connect_fail = Some((vif, self.now_ns + 50_000_000));
            return;
        };
        let now = self.now_us();
        let ap = self.ap.as_mut().unwrap();
        let bssid = ap.cfg.bssid;
        let mut f = mgmt_header(11, &bssid, &mac, &bssid);
        f.extend_from_slice(&[0, 0, 1, 0, 0, 0]); // open system, sequence 1
        ap.on_station_tx(&f, now);
        // the association request's IEs: the SSID, rates, then what the host gave
        let mut req = vec![0, ssid.len() as u8];
        req.extend_from_slice(&ssid);
        req.extend_from_slice(&[1, 8, 0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24]);
        req.extend_from_slice(&ies);
        self.connect_ies = req;
        self.link = Link::Authenticating(vif);
    }

    /// The connect indication: success (`status` 0) with the association response's IEs.
    fn connect_ind(&mut self, vif: u8, status: u16, aid: u16, rsp_ies: &[u8]) {
        let freq = self.ap_freq().unwrap_or(2437);
        let bssid = self.ap.as_ref().map(|a| a.cfg.bssid).unwrap_or([0; 6]);
        let req: &[u8] = if status == 0 { &self.connect_ies } else { &[] };
        let rsp: &[u8] = if status == 0 { rsp_ies } else { &[] };
        let mut r = Vec::with_capacity(48 + req.len() + rsp.len());
        r.extend_from_slice(&status.to_le_bytes());
        r.extend_from_slice(&bssid);
        r.extend_from_slice(&[0, vif, AP_STA_IDX, 0, 0, 0]); // roamed, vif, AP station, channel context, qos, acm
        r.extend_from_slice(&(req.len() as u16).to_le_bytes());
        r.extend_from_slice(&(rsp.len() as u16).to_le_bytes());
        r.extend_from_slice(&aid.to_le_bytes());
        // the channel: 2.4 GHz, 20 MHz
        r.extend_from_slice(&[0, 0]);
        r.extend_from_slice(&freq.to_le_bytes());
        r.extend_from_slice(&freq.to_le_bytes());
        r.extend_from_slice(&0u16.to_le_bytes());
        r.extend_from_slice(&[20, 0]);
        r.extend_from_slice(&[0, 0]);
        // WMM defaults: aifsn | cwmin << 4 | cwmax << 8 | txop << 12, BK BE VI VO
        for (aifsn, cwmin, cwmax, txop) in [(7u32, 4u32, 10u32, 0u32), (3, 4, 10, 0), (2, 3, 4, 94), (2, 2, 3, 47)] {
            r.extend_from_slice(&(aifsn | cwmin << 4 | cwmax << 8 | txop << 12).to_le_bytes());
        }
        let req = req.to_vec();
        r.extend_from_slice(&req);
        r.extend_from_slice(rsp);
        self.cfm(SM_CONNECT_IND, &r);
    }

    /// A data packet from the host: the TX descriptor, then one 802.3 frame (or a bundle).
    fn tx_packet(&mut self, d: &[u8]) {
        if d.len() < 96 {
            return;
        }
        let flags = le16(d, 82);
        let ext = d[89];
        if flags & 1 << 3 != 0 {
            // a management frame: done, acknowledged
            let mut c = le16(d, 84).to_le_bytes().to_vec();
            c.extend_from_slice(&[1, 0]);
            self.event(EVT_MGMT_CFM, &c);
            return;
        }
        let mut frames = Vec::new();
        if ext & 1 << 1 != 0 {
            let count = le16(d, 34) as usize;
            let mut pos = 96 + 16;
            for _ in 0..count {
                let (len, total) = (le16(d, pos + 4) as usize, le16(d, pos + 6) as usize);
                let Some(f) = d.get(pos + 8..pos + 8 + len) else { break };
                frames.push(f.to_vec());
                pos += 8 + total.max(len);
            }
        } else {
            let len = le16(d, 32) as usize;
            if let Some(f) = d.get(96..96 + len) {
                frames.push(f.to_vec());
            }
        }
        for f in frames {
            self.station_tx(&f);
        }
        if ext & 1 != 0 {
            self.event(EVT_EAPOL_M4_TX_STATUS, &[1]);
        }
    }

    /// The station sends an 802.3 frame: to the access point (EAPOL) and its network.
    fn station_tx(&mut self, eth: &[u8]) {
        let Link::Connected(_) = self.link else { return };
        if eth.len() < 14 {
            return;
        }
        self.stats.tx_frames += 1;
        let now = self.now_us();
        let Some(ap) = self.ap.as_mut() else { return };
        let bssid = ap.cfg.bssid;
        let mut f = Vec::with_capacity(eth.len() + 18);
        f.extend_from_slice(&0x0108u16.to_le_bytes()); // data, to the DS
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(&bssid);
        f.extend_from_slice(&eth[6..12]);
        f.extend_from_slice(&eth[0..6]);
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(&[0xaa, 0xaa, 0x03, 0, 0, 0]);
        f.extend_from_slice(&eth[12..]);
        let Some(data) = ap.on_station_tx(&f, now) else { return };
        let Some(out) = data_to_eth(&data) else { return };
        let replies = self.net.as_mut().map(|n| n.handle(&out, now)).unwrap_or_default();
        for r in replies {
            self.station_rx(&r);
        }
    }

    /// An 802.3 frame for the station, as an RX packet on the data function (2).
    fn station_rx(&mut self, eth: &[u8]) {
        let Link::Connected(vif) = self.link else { return };
        self.stats.rx_frames += 1;
        let freq = self.ap_freq().unwrap_or(2437);
        // wq_rx_hdr (16), then hw_rxhdr (64: the 48-byte hw_vect, phy_info at 48, the flags
        // word at 56, the pattern at 60), then the frame
        let mut p = vec![0u8; RX_HDR_LEN];
        p[0] = 1; // RX_STAT_FORWARD
        p[16..18].copy_from_slice(&(eth.len() as u16).to_le_bytes());
        p[30] = -40i8 as u8; // rx_vec_1's legacy RSSI
        p[66..68].copy_from_slice(&freq.to_le_bytes()); // primary 20 MHz
        p[68..70].copy_from_slice(&freq.to_le_bytes()); // center 1
        p[73] = vif;
        p[74] = AP_STA_IDX;
        p[75] = 0xff;
        p.extend_from_slice(eth);
        let pkt = self.htc(HTC_PKT, 0, 0, &p);
        self.rx[1].push(pkt);
    }

    /// A frame the access point put on the air.
    fn air(&mut self, f: &[u8]) {
        if f.len() < 24 {
            return;
        }
        let fc = le16(f, 0);
        let (ty, st) = ((fc >> 2) & 3, (fc >> 4) & 0xf);
        match (ty, st, self.link) {
            (0, 5, _) => {
                for s in self.scans.iter_mut().filter(|s| s.probed) {
                    s.heard.push(f.to_vec());
                }
            }
            (0, 11, Link::Authenticating(vif)) if f.len() >= 30 => {
                if le16(f, 28) != 0 {
                    self.link = Link::Idle;
                    self.connect_ind(vif, le16(f, 28), 0, &[]);
                    return;
                }
                let mac = self.vifs[vif as usize].map(|v| v.mac).unwrap_or(self.mac);
                let now = self.now_us();
                let Some(ap) = self.ap.as_mut() else { return };
                let bssid = ap.cfg.bssid;
                let mut a = mgmt_header(0, &bssid, &mac, &bssid);
                a.extend_from_slice(&0x0431u16.to_le_bytes()); // ESS, privacy, short preamble and slot
                a.extend_from_slice(&10u16.to_le_bytes()); // listen interval
                a.extend_from_slice(&self.connect_ies);
                ap.on_station_tx(&a, now);
                self.link = Link::Associating(vif);
            }
            (0, 1, Link::Associating(vif)) if f.len() >= 30 => {
                let status = le16(f, 26);
                let aid = le16(f, 28) & 0x3fff;
                if status == 0 {
                    self.link = Link::Connected(vif);
                } else {
                    self.link = Link::Idle;
                }
                let rsp = f[30..].to_vec();
                self.connect_ind(vif, status, aid, &rsp);
            }
            (2, _, Link::Connected(_)) => {
                if let Some(eth) = from_ds_to_eth(f) {
                    self.station_rx(&eth);
                }
            }
            _ => {}
        }
    }

    /// Time: the access point's frames, scans and connects that finish, the network's traffic.
    pub fn tick(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
        let now_us = self.now_us();
        let frames = self.ap.as_mut().map(|ap| ap.step(now_us)).unwrap_or_default();
        for a in frames {
            self.air(&a.frame);
        }
        while let Some(i) = self.scans.iter().position(|s| s.due_ns <= self.now_ns) {
            let s = self.scans.remove(i);
            self.scan_done(s);
        }
        if let Some((vif, due)) = self.connect_fail {
            if due <= self.now_ns {
                self.connect_fail = None;
                self.connect_ind(vif, 1, 0, &[]);
            }
        }
        if matches!(self.link, Link::Connected(_)) {
            let frames = self.net.as_mut().map(|n| n.poll(now_us)).unwrap_or_default();
            for f in frames {
                self.station_rx(&f);
            }
        }
    }

    /// When `tick` next has something to do (ns).
    pub fn next_event(&self) -> Option<u64> {
        let scan = self.scans.iter().map(|s| s.due_ns).min();
        let fail = self.connect_fail.map(|(_, d)| d);
        let air = self.ap.as_ref().and_then(|ap| ap.queue.iter().map(|a| a.at_us * 1000).min());
        let net = matches!(self.link, Link::Connected(_)).then_some(self.now_ns + 2_000_000);
        [scan, fail, air, net].into_iter().flatten().min()
    }

    pub fn report(&self) -> String {
        let s = &self.stats;
        let state = if self.fw_status & FW_WIFI_RUNNING == 0 {
            if self.fw_status & FW_DTOP_RUNNING != 0 { "DTOP booted, Wi-Fi firmware not started".to_string() } else if s.boot_bytes > 0 { format!("{} bytes of DTOP in the boot ROM", s.boot_bytes) } else { "never probed".to_string() }
        } else {
            let link = match (self.link, self.ap.as_ref()) {
                (Link::Connected(_), Some(ap)) => format!("associated with '{}'", ap.cfg.ssid),
                (_, Some(ap)) => format!("not associated ('{}' in range)", ap.cfg.ssid),
                (_, None) => "no access point in range".to_string(),
            };
            let ip = self.ip.map(|i| format!(", address {}.{}.{}.{}", i[0], i[1], i[2], i[3])).unwrap_or_default();
            format!("firmware up ({} BMI exchanges), {} messages, {} scans, {link}{ip}, {} frames out, {} in", s.bmi, s.messages, s.scans, s.tx_frames, s.rx_frames)
        };
        let unknown = if s.unknown.is_empty() { String::new() } else { format!("; unanswered requests {:04x?}", s.unknown) };
        format!("Wi-Fi (WQ9201S on SDMMC1): {state}{unknown}")
    }
}

/// The access point's station index in the firmware.
const AP_STA_IDX: u8 = 0;
/// An RX data packet's headers before the frame (`wq_rx_hdr` + `hw_rxhdr`, as the driver's
/// aarch64 build lays them out).
const RX_HDR_LEN: usize = 80;

/// A management frame's header: subtype `st`, to `a1`, from `a2`, BSSID `a3`.
fn mgmt_header(st: u16, a1: &[u8; 6], a2: &[u8; 6], a3: &[u8; 6]) -> Vec<u8> {
    let mut f = Vec::with_capacity(64);
    f.extend_from_slice(&(st << 4).to_le_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(a1);
    f.extend_from_slice(a2);
    f.extend_from_slice(a3);
    f.extend_from_slice(&[0, 0]);
    f
}

/// An 802.11 data frame from the DS -> its 802.3 frame (DA = addr1, SA = addr3), without the
/// CCMP header and MIC the access point leaves on a protected one.
fn from_ds_to_eth(f: &[u8]) -> Option<Vec<u8>> {
    let fc = le16(f, 0);
    let st = (fc >> 4) & 0xf;
    if st & 4 != 0 {
        return None; // null frames
    }
    let hdr = if st & 8 != 0 { 26 } else { 24 };
    let mut body = f.get(hdr..)?;
    if fc & 0x4000 != 0 {
        body = body.get(8..body.len().checked_sub(8)?)?;
    }
    if body.len() < 8 || body[0] != 0xaa {
        return None;
    }
    let mut e = Vec::with_capacity(f.len());
    e.extend_from_slice(&f[4..10]);
    e.extend_from_slice(&f[16..22]);
    e.extend_from_slice(&body[6..]);
    Some(e)
}

impl SdioFunctions for Wq9201s {
    fn functions(&self) -> u8 {
        7
    }
    fn manfid(&self) -> (u16, u16) {
        (IDS[0].0, IDS[0].1)
    }
    fn function_id(&self, func: u8) -> (u16, u16) {
        let (v, d, _) = IDS[(func.clamp(1, 7) - 1) as usize];
        (v, d)
    }
    fn function_class(&self, func: u8) -> u8 {
        IDS[(func.clamp(1, 7) - 1) as usize].2
    }
    fn max_block_size(&self, _func: u8) -> u16 {
        512
    }
    fn read(&mut self, _func: u8, _addr: u32) -> u8 {
        0
    }
    fn write(&mut self, _func: u8, _addr: u32, _value: u8) {}
    fn read_block(&mut self, func: u8, addr: u32, _incr: bool, out: &mut [u8]) {
        out.fill(0);
        if !(1..=3).contains(&func) || self.fw_status & FW_DTOP_RUNNING == 0 {
            return;
        }
        let f = (func - 1) as usize;
        if addr == INFO_ADDR {
            let info = self.info();
            let n = out.len().min(256);
            out[..n].copy_from_slice(&info[..n]);
            return;
        }
        let want = addr as usize;
        let fifo = &mut self.rx[f];
        let n = want.min(fifo.committed.len()).min(out.len());
        for (b, v) in out.iter_mut().zip(fifo.committed.drain(..n)) {
            *b = v;
        }
        fifo.bus = fifo.bus.wrapping_add(n as u32);
        fifo.commit();
        let at = (want + 3) & !3;
        if out.len() >= at + 256 {
            let info = self.info();
            out[at..at + 256].copy_from_slice(&info);
        }
    }
    fn write_block(&mut self, func: u8, addr: u32, _incr: bool, data: &[u8]) {
        if func == 1 && self.fw_status & FW_DTOP_RUNNING == 0 {
            self.boot_bulk(data);
        } else {
            self.tx_burst(func, addr, data);
        }
    }
    fn pending(&self) -> u8 {
        if self.fw_status & FW_DTOP_RUNNING == 0 {
            return 0;
        }
        let mut p = 0;
        for f in 0..3 {
            let bit = 1 << f;
            if (self.accu_int & bit != 0 && self.rx[f].unread()) || self.buf_int & bit != 0 {
                p |= 1 << (f + 1);
            }
        }
        p
    }
    fn vendor_read(&mut self, addr: u8) -> u8 {
        match addr {
            REG_CFG_MODE => CFG_MODE,
            REG_RCV2 => self.rcv2,
            REG_ACCU_LEN_INT => self.accu_int,
            REG_BUF_AVAIL_INT => self.buf_int,
            REG_ROM_VER => ROM_VERSION,
            REG_RESUME_ACK => self.resume_ack,
            REG_FW => self.fw_status,
            _ => 0,
        }
    }
    fn vendor_write(&mut self, addr: u8, v: u8) {
        match addr {
            REG_RCV2 => self.rcv2 = v,
            REG_SUSPEND_INT | REG_RESUME_INT => self.resume_ack |= v,
            REG_RESUME_ACK_CLR => self.resume_ack &= !v,
            REG_BUF_AVAIL_SET => self.buf_int |= v,
            REG_BUF_AVAIL_CLR => self.buf_int &= !v,
            REG_ACCU_LEN_SET => self.accu_int |= v,
            REG_ACCU_LEN_CLR => self.accu_int &= !v,
            _ => {}
        }
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adma(records: &[(u32, Vec<u8>)]) -> (u32, Vec<u8>) {
        let mut d = Vec::new();
        let mut sum = 0;
        for (vqid, p) in records {
            d.extend_from_slice(&((p.len() + 4) as u32).to_le_bytes());
            d.extend_from_slice(&vqid.to_le_bytes());
            d.extend_from_slice(p);
            sum += p.len() as u32 + 4;
        }
        d.resize((d.len() + 255) & !255, 0);
        (sum, d)
    }

    fn bmi_req(cmd: u8, data: &[u8]) -> Vec<u8> {
        let mut p = ((16 + data.len()) as u32).to_be_bytes().to_vec();
        p.extend_from_slice(&BMI_MAGIC_REQ.to_le_bytes());
        p.extend_from_slice(&[cmd, 0, 0, 0]);
        p.extend_from_slice(&(data.len() as u32).to_le_bytes());
        p.extend_from_slice(&[0; 4]);
        p.extend_from_slice(data);
        p
    }

    /// Read what function `func` holds, as the host does: the status block, then the burst.
    fn drain(c: &mut Wq9201s, func: u8) -> Vec<u8> {
        let mut info = [0u8; 256];
        c.read_block(func, INFO_ADDR, false, &mut info);
        let f = (func - 1) as usize;
        let l = le32(&info, 4 * f).wrapping_sub(le32(&info, 0x1c + 4 * f)) as usize;
        let mut out = vec![0; ((l + 255) & !255) + 256];
        c.read_block(func, l as u32, false, &mut out);
        let tail = &out[(l + 3) & !3..];
        assert_eq!(le32(tail, 4 * f), le32(tail, 0x1c + 4 * f), "the trailing block shows it read");
        out.truncate(l);
        out
    }

    fn booted() -> Wq9201s {
        let mut c = Wq9201s::new([2, 0x9d, 0x0c, 0, 0, 2]);
        assert_eq!(c.vendor_read(REG_ROM_VER), 0x11);
        assert_eq!(c.vendor_read(REG_FW), FW_DTOP_READY);
        let mut bulk = 0x5751_4657u32.to_be_bytes().to_vec();
        bulk.extend_from_slice(&100u32.to_le_bytes());
        bulk.extend_from_slice(&0u32.to_le_bytes());
        bulk.extend_from_slice(&100u32.to_le_bytes());
        bulk.resize(4352, 0);
        c.write_block(1, 0, false, &bulk);
        assert_eq!(c.vendor_read(REG_FW) & FW_DTOP_RUNNING, FW_DTOP_RUNNING);
        for f in 0..3 {
            c.vendor_write(REG_ACCU_LEN_SET, 1 << f);
        }
        c
    }

    /// TX records whose lengths are the guest's to get wrong: an empty payload (len 4), a length
    /// short of its vqid, and one that would wrap `pos + 4 + len` on a 32-bit host, all end the
    /// burst (or carry nothing) without a panic.
    #[test]
    fn bad_record_lengths_end_the_burst() {
        let mut c = booted();
        for len in [4u32, 3, 0, u32::MAX - 3, u32::MAX] {
            let mut d = len.to_le_bytes().to_vec();
            d.extend_from_slice(&7u32.to_le_bytes());
            d.extend_from_slice(&[0; 8]);
            c.tx_burst(1, u32::MAX, &d);
        }
    }

    #[test]
    fn bmi_chip_info_then_wifi_start_announces_the_firmware() {
        let mut c = booted();
        let (a, d) = adma(&[(7, bmi_req(BMI_GET_CHIP_INFO, &[]))]);
        c.write_block(1, a, false, &d);
        assert_eq!(c.pending() & 2, 2, "function 1 interrupts");
        let r = drain(&mut c, 1);
        assert_eq!(&r[..4], &BMI_MAGIC_REPLY.to_be_bytes());
        assert_eq!(r.len(), 24 + 32);
        assert_eq!(le16(&r, 24), 0x4366);
        assert_eq!(c.pending() & 2, 0);
        let (a, d) = adma(&[(7, bmi_req(BMI_START_WIFI_SYS, &[]))]);
        c.write_block(1, a, false, &d);
        drain(&mut c, 1);
        let ev = drain(&mut c, 3);
        assert_eq!(ev[0], 0x33);
        assert_eq!(le32(&ev, 4) & 3, HTC_EVT);
        assert_eq!(le32(&ev, 8), EVT_FWREADY);
        assert_eq!((le32(&ev, 0) >> 11) & 7, QID_MSG);
        assert_eq!(((le32(&ev, 0) >> 14) & 0x3fff) as usize * 4, ev.len());
    }

    fn cmd(c: &mut Wq9201s, id: u16, param: &[u8]) -> Vec<(u32, u16, Vec<u8>)> {
        let mut m = id.to_le_bytes().to_vec();
        m.extend_from_slice(&[0, 0, 31, 0]);
        m.extend_from_slice(&(param.len() as u16).to_le_bytes());
        m.extend_from_slice(param);
        let mut h = vec![0u8; 24];
        h[0] = 0x33;
        h[4] = HTC_CMD as u8;
        h[20..24].copy_from_slice(&(m.len() as u32).to_le_bytes());
        h.extend_from_slice(&m);
        let (a, d) = adma(&[(2, h)]);
        c.write_block(3, a, false, &d);
        events(c)
    }

    fn events(c: &mut Wq9201s) -> Vec<(u32, u16, Vec<u8>)> {
        let raw = drain(c, 3);
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < raw.len() {
            let dw = ((le32(&raw, pos) >> 14) & 0x3fff) as usize * 4;
            let p = &raw[pos..pos + dw];
            let len = le32(p, 20) as usize;
            let body = &p[24..24 + len];
            assert_eq!(le16(body, 6) as usize + 8, len, "buf_len is 8 + param_len");
            out.push((le32(p, 8), le16(body, 0), body[8..].to_vec()));
            pos += dw;
        }
        out
    }

    #[test]
    fn requests_are_acknowledged_then_confirmed_with_exact_sizes() {
        let mut c = booted();
        let e = cmd(&mut c, MM_VERSION_REQ, &[]);
        assert_eq!(e[0], (EVT_MSG_ACK, MM_VERSION_REQ, vec![]));
        assert_eq!((e[1].0, e[1].1, e[1].2.len()), (EVT_MSG, MM_VERSION_REQ + 1, 36));
        assert_eq!(le32(&e[1].2, 20), 0x8601);
        let e = cmd(&mut c, MM_VERSION_EXT_REQ, &[]);
        assert_eq!(e[1].2.len(), 23);
        assert_eq!(&e[1].2[..7], &[0x69, 2, 0x9d, 0x0c, 0, 0, 2]);
        let mut add = vec![0u8; 10];
        add[2..8].copy_from_slice(&[2, 0x9d, 0x0c, 0, 0, 2]);
        let e = cmd(&mut c, MM_ADD_IF_REQ, &add);
        assert_eq!(e[1].2, vec![0, 0]);
        let e = cmd(&mut c, MM_ADD_IF_REQ, &add);
        assert_eq!(e[1].2, vec![0, 1], "the next free interface");
        let e = cmd(&mut c, 0x0084, &[0]);
        assert_eq!(e.len(), 1, "a nonblocking request: the acknowledgement only");
    }

    #[test]
    fn scan_finds_the_access_point_and_connect_associates() {
        let mut c = booted();
        c.attach_ap(ApConfig::parse("ssid=duck-sim").unwrap(), VirtualNet::new(false));
        let mac = [2, 0x9d, 0x0c, 0, 0, 2];
        let mut add = vec![0u8; 10];
        add[2..8].copy_from_slice(&mac);
        cmd(&mut c, MM_ADD_IF_REQ, &add);
        let mut scan = vec![0u8; 340];
        scan[0..2].copy_from_slice(&2437u16.to_le_bytes());
        scan[330] = 0;
        scan[331] = 1;
        scan[332] = 1; // one wildcard SSID
        let e = cmd(&mut c, SCANU_START_REQ, &scan);
        assert_eq!(e.len(), 1);
        c.tick(200_000_000);
        let e = events(&mut c);
        assert_eq!(e[0].1, SCANU_RESULT_IND);
        let frame = &e[0].2[12..];
        assert_eq!(&frame[38..46], b"duck-sim", "a probe response with the SSID first");
        assert_eq!(e[1], (EVT_MSG, SCANU_START_CFM, vec![0, 0, 1]));
        let mut conn = vec![0u8; 64];
        conn[0] = 8;
        conn[1..9].copy_from_slice(b"duck-sim");
        conn[34..40].copy_from_slice(&[0xff; 6]);
        let e = cmd(&mut c, SM_CONNECT_REQ, &conn);
        assert_eq!(e[1], (EVT_MSG, SM_CONNECT_REQ + 1, vec![0]));
        c.tick(201_000_000);
        c.tick(202_000_000);
        let e = events(&mut c);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].1, SM_CONNECT_IND);
        assert_eq!(le16(&e[0].2, 0), 0, "associated");
        assert_eq!(le16(&e[0].2, 22), 2437);
        // DHCP discover from the station: an offer comes back as an RX packet on function 2
        let dhcp = dhcp_discover(&mac);
        let mut pkt = vec![0u8; 96];
        pkt[32..34].copy_from_slice(&(dhcp.len() as u16).to_le_bytes());
        pkt.extend_from_slice(&dhcp);
        let mut h = vec![0u8; 24];
        h[0] = 0x33;
        h[4] = HTC_PKT as u8;
        h[20..24].copy_from_slice(&(pkt.len() as u32).to_le_bytes());
        h.extend_from_slice(&pkt);
        let (a, d) = adma(&[(1, h)]);
        c.write_block(2, a, false, &d);
        let rx = drain(&mut c, 2);
        assert!(!rx.is_empty(), "the DHCP server answered");
        assert_eq!(le32(&rx, 4) & 3, HTC_PKT);
        assert_eq!(rx[24], 1, "forwarded");
        assert_eq!(rx[24 + 73], 0, "for interface 0");
        assert_eq!(&rx[24 + RX_HDR_LEN..24 + RX_HDR_LEN + 6], &mac, "an 802.3 frame to the station");
    }

    fn dhcp_discover(mac: &[u8; 6]) -> Vec<u8> {
        let mut bootp = vec![0u8; 240];
        bootp[0] = 1;
        bootp[1] = 1;
        bootp[2] = 6;
        bootp[4..8].copy_from_slice(&[1, 2, 3, 4]);
        bootp[28..34].copy_from_slice(mac);
        bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
        bootp.extend_from_slice(&[53, 1, 1, 255]);
        let mut udp = 68u16.to_be_bytes().to_vec();
        udp.extend_from_slice(&67u16.to_be_bytes());
        udp.extend_from_slice(&((8 + bootp.len()) as u16).to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(&bootp);
        let mut ip = vec![0x45, 0];
        ip.extend_from_slice(&((20 + udp.len()) as u16).to_be_bytes());
        ip.extend_from_slice(&[0, 0, 0, 0, 64, 17, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255]);
        let mut sum = 0u32;
        for i in (0..20).step_by(2) {
            sum += u16::from_be_bytes([ip[i], ip[i + 1]]) as u32;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        ip[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        ip.extend_from_slice(&udp);
        let mut eth = vec![0xff; 6];
        eth.extend_from_slice(mac);
        eth.extend_from_slice(&[0x08, 0x00]);
        eth.extend_from_slice(&ip);
        eth
    }
}
