//! A Bluetooth controller on an HCI UART (H4 framing), as Linux's `hci_uart` and BlueZ bring
//! one up: the Microduck's WQ9201S, which Pollen's `wq9201s-bt-attach` attaches with
//! `btattach -P h4` at 1.5 Mbaud. No vendor setup runs for H4, so what the host needs is the
//! core specification's controller side:
//!
//! - the commands Linux's `hci_sync` init sends, answered with the return parameters it parses
//!   (version, features, supported commands, buffer sizes, the address, names and scan
//!   settings): a dual-mode Bluetooth 5.0 controller with legacy LE advertising, whose
//!   supported-commands bitmap is empty, so the host sends only the commands every controller
//!   has;
//! - every other command: Command Complete with success and no return parameters, or for the
//!   commands the specification answers with Command Status (inquiry, connecting, encryption,
//!   remote requests), Command Status with success. An inquiry ends at once with nothing
//!   found;
//! - no radio: advertising and scanning are accepted and nothing is ever heard; no connection
//!   completes.
//!
//! The host's ACL and SCO data have nowhere to go and are dropped.
use std::collections::VecDeque;

const CMD: u8 = 0x01;
const ACL: u8 = 0x02;
const SCO: u8 = 0x03;
const EVT: u8 = 0x04;
const ISO: u8 = 0x05;
const EVT_INQUIRY_COMPLETE: u8 = 0x01;
const EVT_COMMAND_COMPLETE: u8 = 0x0e;
const EVT_COMMAND_STATUS: u8 = 0x0f;

/// The commands the specification answers with Command Status.
const STATUS_ONLY: &[u16] = &[
    0x0401, // Inquiry
    0x0405, // Create Connection
    0x0406, // Disconnect
    0x0408, // Add SCO Connection
    0x0409, // Accept Connection Request
    0x040a, // Reject Connection Request
    0x0411, // Authentication Requested
    0x0413, // Set Connection Encryption
    0x0419, // Remote Name Request
    0x041b, // Read Remote Supported Features
    0x041c, // Read Remote Extended Features
    0x041d, // Read Remote Version Information
    0x0428, // Setup Synchronous Connection
    0x0429, // Accept Synchronous Connection Request
    0x200d, // LE Create Connection
    0x2013, // LE Connection Update
    0x2016, // LE Read Remote Features
    0x2019, // LE Enable Encryption
    0x2043, // LE Extended Create Connection
];

pub struct HciController {
    /// The controller's public address, as written (most significant byte first).
    pub address: [u8; 6],
    pub name: String,
    rx: Vec<u8>,
    /// What the controller sends to the host.
    pub out: VecDeque<u8>,
    pub commands: u64,
    pub resets: u64,
    pub dropped: u64,
    /// Opcodes answered with the generic success (for the run's report).
    pub generic: Vec<u16>,
}

impl HciController {
    pub fn new(address: [u8; 6], name: &str) -> Self {
        HciController { address, name: name.into(), rx: Vec::new(), out: VecDeque::new(), commands: 0, resets: 0, dropped: 0, generic: Vec::new() }
    }

    /// Bytes from the host.
    pub fn feed(&mut self, data: &[u8]) {
        self.rx.extend_from_slice(data);
        while let Some(n) = self.packet_len() {
            let packet: Vec<u8> = self.rx.drain(..n).collect();
            if packet[0] == CMD {
                self.command(u16::from_le_bytes([packet[1], packet[2]]), &packet[4..]);
            } else {
                self.dropped += 1;
            }
        }
    }

    /// The length of the whole packet at the front of `rx`, once it is all there. A byte that
    /// starts no packet is dropped (as the host's `hci_uart` resynchronises).
    fn packet_len(&mut self) -> Option<usize> {
        loop {
            let &kind = self.rx.first()?;
            let (header, len) = match kind {
                CMD if self.rx.len() >= 4 => (4, usize::from(self.rx[3])),
                ACL | ISO if self.rx.len() >= 5 => (5, usize::from(u16::from_le_bytes([self.rx[3], self.rx[4]]) & 0x3fff)),
                SCO if self.rx.len() >= 4 => (4, usize::from(self.rx[3])),
                CMD | ACL | ISO | SCO => return None,
                _ => {
                    self.rx.remove(0);
                    self.dropped += 1;
                    continue;
                }
            };
            return (self.rx.len() >= header + len).then_some(header + len);
        }
    }

    fn event(&mut self, code: u8, params: &[u8]) {
        self.out.extend([EVT, code, params.len() as u8]);
        self.out.extend(params);
    }

    fn complete(&mut self, op: u16, ret: &[u8]) {
        let mut p = vec![1];
        p.extend_from_slice(&op.to_le_bytes());
        p.push(0); // success
        p.extend_from_slice(ret);
        self.event(EVT_COMMAND_COMPLETE, &p);
    }

    fn command(&mut self, op: u16, params: &[u8]) {
        self.commands += 1;
        if STATUS_ONLY.contains(&op) {
            let mut p = vec![0, 1];
            p.extend_from_slice(&op.to_le_bytes());
            self.event(EVT_COMMAND_STATUS, &p);
            if op == 0x0401 {
                self.event(EVT_INQUIRY_COMPLETE, &[0]);
            }
            return;
        }
        let mut addr = self.address;
        addr.reverse(); // BD_ADDR goes least significant byte first
        let ret: Vec<u8> = match op {
            0x0c03 => {
                self.resets += 1;
                vec![]
            }
            // Read Local Version Information: HCI 5.0, LMP 5.0, The Linux Foundation (0x05f1)
            0x1001 => vec![0x09, 0x00, 0x00, 0x09, 0xf1, 0x05, 0x00, 0x00],
            // Read Local Supported Commands: none beyond the mandatory
            0x1002 => vec![0; 64],
            // Read Local Supported Features: BR/EDR with SSP, eSCO, EDR, and LE (no extended
            // features pages)
            0x1003 => vec![0xbf, 0xfe, 0x0f, 0xfe, 0xdb, 0xff, 0x7b, 0x07],
            // Read Local Extended Features: the page asked for, max page 0
            0x1004 => vec![params.first().copied().unwrap_or(0), 0, 0, 0, 0, 0, 0, 0, 0, 0],
            // Read Buffer Size: ACL 1021 x 8, SCO 64 x 4
            0x1005 => vec![0xfd, 0x03, 64, 8, 0, 4, 0],
            0x1009 => addr.to_vec(),
            // Read Local Supported Codecs: none
            0x100b => vec![0, 0],
            0x0c0d => vec![0, 0, 0, 0],       // Read Stored Link Key: none
            0x0c12 => vec![0, 0],             // Delete Stored Link Key: none deleted
            0x0c14 => {
                let mut n = self.name.clone().into_bytes();
                n.resize(248, 0);
                n
            }
            0x0c1b => vec![0x00, 0x08, 0x12, 0x00], // Read Page Scan Activity: 1.28 s, 11.25 ms
            0x0c23 => vec![0, 0, 0],                // Read Class of Device
            0x0c25 => vec![0x60, 0x00],             // Read Voice Setting
            0x0c2d => vec![params.first().copied().unwrap_or(0), params.get(1).copied().unwrap_or(0), 4], // Read Transmit Power Level
            0x0c38 => vec![1],                      // Read Number Of Supported IAC
            0x0c39 => vec![1, 0x33, 0x8b, 0x9e],    // Read Current IAC LAP: the GIAC
            0x0c46 => vec![0],                      // Read Page Scan Type
            0x0c58 => vec![4],                      // Read Inquiry Response TX Power Level
            0x1405 => vec![params.first().copied().unwrap_or(0), params.get(1).copied().unwrap_or(0), 0xc4], // Read RSSI
            0x2002 => vec![0xfb, 0x00, 8],          // LE Read Buffer Size: 251 x 8
            0x2060 => vec![0xfb, 0x00, 8, 0, 0, 0], // LE Read Buffer Size v2: no ISO
            0x2003 => vec![0x01, 0, 0, 0, 0, 0, 0, 0], // LE features: encryption
            0x2007 => vec![4],                      // LE Read Advertising Channel TX Power
            0x200f => vec![8],                      // LE Read Accept List Size
            0x2017 => vec![0; 16],                  // LE Encrypt (no radio, no peers)
            0x2018 => (0..8).map(|i| (self.commands as u8).wrapping_mul(31).wrapping_add(i * 47)).collect(), // LE Rand
            0x201c => vec![0xff, 0xff, 0xff, 0xff, 0xff, 0x03, 0, 0], // LE Read Supported States
            0x2023 => vec![0x1b, 0x00, 0x48, 0x01], // LE Read Suggested Default Data Length
            0x202a => vec![8],                      // LE Read Resolving List Size
            0x202f => vec![0xfb, 0x00, 0x48, 0x08, 0xfb, 0x00, 0x48, 0x08], // LE Read Maximum Data Length
            0x203a => vec![0x1f, 0x00],             // LE Read Maximum Advertising Data Length
            0x203b => vec![1],                      // LE Read Number of Supported Advertising Sets
            0x204b => vec![0xec, 0x04],             // LE Read Transmit Power: -20..4 dBm
            _ => {
                if !self.generic.contains(&op) && self.generic.len() < 64 {
                    self.generic.push(op);
                }
                vec![]
            }
        };
        self.complete(op, &ret);
    }

    /// One line for the run's report.
    pub fn report(&self) -> String {
        let a = self.address;
        format!(
            "Bluetooth (HCI over UART1): {} commands, {} resets, address {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}{}",
            self.commands, self.resets, a[0], a[1], a[2], a[3], a[4], a[5],
            if self.dropped > 0 { format!(", {} data packets with no radio to carry them", self.dropped) } else { String::new() }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(c: &mut HciController) -> Vec<u8> {
        c.out.drain(..).collect()
    }

    #[test]
    fn reset_and_address() {
        let mut c = HciController::new([0x02, 0x9d, 0x0c, 0x00, 0x00, 0x01], "duck");
        c.feed(&[CMD, 0x03, 0x0c, 0]);
        assert_eq!(take(&mut c), [EVT, EVT_COMMAND_COMPLETE, 4, 1, 0x03, 0x0c, 0]);
        // split across feeds, as a UART delivers it
        c.feed(&[CMD, 0x09]);
        c.feed(&[0x10, 0]);
        assert_eq!(take(&mut c), [EVT, EVT_COMMAND_COMPLETE, 10, 1, 0x09, 0x10, 0, 0x01, 0x00, 0x00, 0x0c, 0x9d, 0x02]);
    }

    #[test]
    fn inquiry_is_status_then_complete() {
        let mut c = HciController::new([0; 6], "duck");
        c.feed(&[CMD, 0x01, 0x04, 5, 0x33, 0x8b, 0x9e, 8, 0]);
        assert_eq!(take(&mut c), [EVT, EVT_COMMAND_STATUS, 4, 0, 1, 0x01, 0x04, EVT, EVT_INQUIRY_COMPLETE, 1, 0]);
    }

    #[test]
    fn acl_is_dropped_and_noise_skipped() {
        let mut c = HciController::new([0; 6], "duck");
        c.feed(&[0xff, ACL, 0x01, 0x00, 2, 0, 0xaa, 0xbb, CMD, 0x03, 0x0c, 0]);
        assert_eq!(c.dropped, 2);
        assert_eq!(take(&mut c).len(), 7);
    }

    #[test]
    fn local_name_is_248_bytes() {
        let mut c = HciController::new([0; 6], "Microduck");
        c.feed(&[CMD, 0x14, 0x0c, 0]);
        let out = take(&mut c);
        assert_eq!(usize::from(out[2]), 4 + 248);
        assert_eq!(&out[7..16], b"Microduck");
    }
}
