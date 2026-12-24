//! User-mode NAT: guest TCP and UDP flows are relayed through ordinary host sockets.
//!
//! TCP uses bounded buffers in both directions. SYN, data and FIN share one retransmission queue,
//! so a dropped virtual-air frame cannot discard acknowledged guest bytes or strand a handshake.
//! This is a small relay, without window scaling, SACK or congestion control.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use crate::net::packet::{ethernet, ip_packet, transport_checksum, udp_packet, GATEWAY_MAC};

const MSS: usize = 1400;
const WINDOW: u16 = 5840;
const RETRANSMIT_US: u64 = 300_000;
const IDLE_CLOSE_US: u64 = 120_000_000;
const TIME_WAIT_US: u64 = 30_000_000;
const MAX_FLOWS: usize = 64;
/// The most automatic UDP forwards (`auto_udp_forwards`) kept at once.
const MAX_AUTO_UDP: usize = 32;
const MAX_CONNECTS: usize = 8;
const UDP_BATCH: usize = 16;
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;
const PSH: u8 = 0x08;

fn ip(a: &[u8; 4]) -> Ipv4Addr { Ipv4Addr::from(*a) }
/// The host address for a guest destination: the gateway (10.0.2.2) is the host itself, as in
/// QEMU's user-mode networking.
fn address(a: &[u8; 4], port: u16) -> SocketAddr {
    if *a == [10, 0, 2, 2] { return SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port); }
    SocketAddr::new(IpAddr::V4(ip(a)), port)
}

// A permit belongs to the blocking connect worker, not its guest flow. Removing a flow with RST
// must not free a slot while connect_timeout is still running on the host.
static CONNECTING: AtomicUsize = AtomicUsize::new(0);
struct ConnectPermit<'a>(&'a AtomicUsize);
impl<'a> ConnectPermit<'a> {
    fn acquire(counter: &'a AtomicUsize) -> Option<Self> {
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < MAX_CONNECTS).then_some(n + 1)).ok().map(|_| Self(counter))
    }
}
impl Drop for ConnectPermit<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

fn connect(addr: SocketAddr) -> Option<Receiver<io::Result<TcpStream>>> {
    let permit = ConnectPermit::acquire(&CONNECTING)?;
    let (tx, rx) = channel();
    std::thread::Builder::new().name("nat-connect".into()).spawn(move || {
        let _permit = permit;
        let result = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(4))
            .and_then(|sock| { sock.set_nonblocking(true)?; sock.set_nodelay(true)?; Ok(sock) });
        let _ = tx.send(result);
    }).ok()?;
    Some(rx)
}

enum Transport { Connecting(Receiver<io::Result<TcpStream>>), Connected(TcpStream), TimeWait, Closed }
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuestWrite { Open, Draining, Closed }

struct Sent {
    seq: u32,
    flags: u8,
    data: Vec<u8>,
    at_us: u64,
}
impl Sent {
    fn len(&self) -> usize { self.data.len() + usize::from(self.flags & (SYN | FIN) != 0) }
}

struct Tcp {
    guest_mac: [u8; 6], guest_ip: [u8; 4], guest_port: u16, dst_ip: [u8; 4], dst_port: u16,
    transport: Transport,
    guest_write: GuestWrite,
    host_closed: bool,
    our_seq: u32,
    guest_seq: u32,
    guest_window: u16,
    to_host: VecDeque<u8>,
    unacked: VecDeque<Sent>,
    last_activity_us: u64,
    /// opened from the host side (port forwarding): we sent the SYN
    inbound: bool,
}

impl Tcp {
    fn handshake_pending(&self) -> bool { self.unacked.front().is_some_and(|s| s.flags & SYN != 0) }
    fn in_flight(&self) -> usize { self.unacked.iter().map(Sent::len).sum() }

    fn acknowledge(&mut self, ack: u32) {
        let Some(first) = self.unacked.front() else { return };
        let mut count = ack.wrapping_sub(first.seq) as usize;
        if count > self.in_flight() { return; } // old or beyond anything sent
        while count > 0 {
            let sent = self.unacked.front_mut().unwrap();
            let n = sent.len();
            if count < n {
                sent.data.drain(..count);
                sent.seq = ack;
                break;
            }
            count -= n;
            self.unacked.pop_front();
        }
    }

    fn accept(&mut self, seq: u32, data: &[u8], fin: bool) {
        if self.guest_write != GuestWrite::Open || seq != self.guest_seq { return; }
        if data.len() > WINDOW as usize - self.to_host.len() { return; }
        self.to_host.extend(data);
        self.guest_seq = self.guest_seq.wrapping_add(data.len() as u32);
        if fin {
            self.guest_seq = self.guest_seq.wrapping_add(1);
            self.guest_write = GuestWrite::Draining;
        }
    }

    fn segment(&self, flags: u8, data: &[u8], seq: u32) -> Vec<u8> {
        let mut seg = Vec::with_capacity(20 + data.len());
        seg.extend_from_slice(&self.dst_port.to_be_bytes());
        seg.extend_from_slice(&self.guest_port.to_be_bytes());
        seg.extend_from_slice(&seq.to_be_bytes());
        seg.extend_from_slice(&self.guest_seq.to_be_bytes());
        seg.extend_from_slice(&[0x50, flags]);
        seg.extend_from_slice(&(WINDOW - self.to_host.len() as u16).to_be_bytes());
        seg.extend_from_slice(&[0; 4]);
        seg.extend_from_slice(data);
        let check = transport_checksum(&self.dst_ip, &self.guest_ip, 6, &seg);
        seg[16..18].copy_from_slice(&check.to_be_bytes());
        ethernet(&self.guest_mac, &GATEWAY_MAC, 0x0800, &ip_packet(6, &self.dst_ip, &self.guest_ip, &seg))
    }

    fn send(&mut self, flags: u8, data: Vec<u8>, now_us: u64) -> Vec<u8> {
        let frame = self.segment(flags, &data, self.our_seq);
        let sent = Sent { seq: self.our_seq, flags, data, at_us: now_us };
        self.our_seq = self.our_seq.wrapping_add(sent.len() as u32);
        self.unacked.push_back(sent);
        frame
    }

    fn retransmit(&mut self, now_us: u64) -> Option<Vec<u8>> {
        let sent = self.unacked.front_mut()?;
        if now_us.wrapping_sub(sent.at_us) < RETRANSMIT_US { return None; }
        sent.at_us = now_us;
        let sent = self.unacked.front().unwrap();
        Some(self.segment(sent.flags, &sent.data, sent.seq))
    }

    fn closed(&self) -> bool {
        matches!(self.transport, Transport::Closed)
    }
}

/// Preserve every unwritten byte across short writes and WouldBlock. Returns bytes actually sent.
fn flush_pending(writer: &mut impl Write, pending: &mut VecDeque<u8>) -> io::Result<usize> {
    let mut written = 0;
    while !pending.is_empty() {
        match writer.write(pending.as_slices().0) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => { pending.drain(..n); written += n; }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    Ok(written)
}

struct Udp {
    guest_mac: [u8; 6], guest_ip: [u8; 4], guest_port: u16, dst_ip: [u8; 4], dst_port: u16,
    reply_src: [u8; 4], // DNS's guest-visible address, before host resolver redirection
    sock: UdpSocket,
    last_activity_us: u64,
    /// replies already on the socket when the guest sent a new query, delivered first
    queued: Vec<Vec<u8>>,
}

/// A host port relayed to a guest TCP port (QEMU's hostfwd).
struct Forward {
    listener: TcpListener,
    guest_port: u16,
}

/// A host UDP port relayed to a guest UDP port: each datagram the host port receives goes to the
/// guest from the gateway's `local_port` (the host port's own number), and what the guest sends
/// back to that port goes to whoever sent last (one client at a time, as a gamepad has).
struct UdpForward {
    sock: UdpSocket,
    guest_port: u16,
    local_port: u16,
    peer: Option<SocketAddr>,
}

pub struct Nat {
    tcp: Vec<Tcp>,
    forwards: Vec<Forward>,
    udp_forwards: Vec<UdpForward>,
    /// source ports for forwarded connections (as seen by the guest, from the gateway)
    next_fwd_port: u16,
    udp: Vec<Udp>,
    isn: u32,
    pub resolver: [u8; 4],
    /// the host resolver left a query unanswered: no waiting for replies until then
    dns_quiet_until: Option<std::time::Instant>,
    pub log: bool,
    /// The guest may open connections and UDP flows to the host's network (true by default);
    /// false keeps only the forwards, into the guest.
    pub outbound: bool,
    /// A guest UDP port that sends to the gateway gets a host port of the same number on loopback,
    /// forwarded to it (false by default): how a WebRTC peer on the host reaches a guest whose ICE
    /// candidates it was handed with the guest's addresses rewritten to 127.0.0.1, after the
    /// host peer's own candidates were rewritten to the gateway's address.
    pub auto_udp_forwards: bool,
    auto_forwarded: Vec<u16>,
    pub tcp_opened: u64, pub tcp_refused: u64, pub udp_flows: u64,
    pub udp_evicted: u64, pub udp_send_errors: u64,
    pub bytes_to_host: u64, pub bytes_to_guest: u64,
    /// when the host sockets were last polled, host time and the caller's (see `HOST_POLL_EVERY`)
    last_poll: Option<(std::time::Instant, u64)>,
}

/// The NAT polls at most this often, by host time or by the caller's clock (whichever has moved
/// on that far: its timers run on the caller's). A machine services its devices far more often
/// than that, and every poll costs a syscall per socket and listener: unthrottled, polling took a
/// third of an emulated Microduck's main thread with its camera streaming.
const HOST_POLL_EVERY: std::time::Duration = std::time::Duration::from_micros(500);

impl Nat {
    pub fn new(log: bool) -> Self {
        Self { tcp: Vec::new(), forwards: Vec::new(), udp_forwards: Vec::new(), next_fwd_port: 49152, udp: Vec::new(), isn: 0x1000, resolver: host_resolver(), dns_quiet_until: None, log, outbound: true, auto_udp_forwards: false, auto_forwarded: Vec::new(),
            tcp_opened: 0, tcp_refused: 0, udp_flows: 0, udp_evicted: 0, udp_send_errors: 0, bytes_to_host: 0, bytes_to_guest: 0, last_poll: None }
    }

    /// Forward a UDP datagram through a connected socket, which accepts replies only from its peer.
    #[allow(clippy::too_many_arguments, reason = "packet fields stay explicit at the protocol boundary")]
    pub fn udp_out(&mut self, gmac: &[u8; 6], gip: &[u8; 4], sport: u16, dip: &[u8; 4], reply_src: &[u8; 4],
                   dport: u16, payload: &[u8], now_us: u64) {
        self.last_poll = None; // the guest sent: the next poll acts on it at once
        let idx = self.udp.iter().position(|f| f.guest_ip == *gip && f.guest_port == sport && f.dst_ip == *dip && f.dst_port == dport);
        let idx = match idx {
            Some(i) => i,
            None if !self.outbound => return,
            None => {
                let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return };
                if sock.connect(address(dip, dport)).is_err() || sock.set_nonblocking(true).is_err() { return; }
                if self.udp.len() >= MAX_FLOWS {
                    let oldest = self.udp.iter().enumerate().max_by_key(|(_, f)| now_us.wrapping_sub(f.last_activity_us)).unwrap().0;
                    self.udp.remove(oldest);
                    self.udp_evicted += 1;
                    if self.log { eprintln!("[nat] UDP evicted least recently active flow (table full)"); }
                }
                self.udp.push(Udp { guest_mac: *gmac, guest_ip: *gip, guest_port: sport, dst_ip: *dip, dst_port: dport,
                    reply_src: *reply_src, sock, last_activity_us: now_us, queued: Vec::new() });
                self.udp_flows += 1;
                if self.log { eprintln!("[nat] UDP {}:{} -> {}:{} ({} bytes)", ip(gip), sport, ip(dip), dport, payload.len()); }
                self.udp.len() - 1
            }
        };
        let flow = &mut self.udp[idx];
        flow.last_activity_us = now_us;
        if dport == 53 {
            // set earlier replies aside, so the wait below is for this query's reply
            let mut buf = [0; 2048];
            while let Ok(n) = flow.sock.recv(&mut buf) {
                flow.queued.push(buf[..n].to_vec());
            }
        }
        match flow.sock.send(payload) {
            Ok(n) => {
                self.bytes_to_host += n as u64;
                if dport == 53 && self.dns_quiet_until.is_none_or(|t| std::time::Instant::now() >= t) {
                    self.dns_quiet_until = (!wait_for_reply(&flow.sock)).then(|| std::time::Instant::now() + DNS_QUIET);
                    if self.dns_quiet_until.is_some() && self.log {
                        eprintln!("[nat] DNS: the host resolver did not answer; not waiting for it for {}s", DNS_QUIET.as_secs());
                    }
                }
            }
            Err(e) => {
                self.udp_send_errors += 1;
                if self.log { eprintln!("[nat] UDP {}:{} send failed: {}", ip(dip), dport, e); }
            }
        }
    }

    /// Port forwards are configured (the network must find the guest to deliver them).
    pub fn has_forwards(&self) -> bool { !self.forwards.is_empty() || !self.udp_forwards.is_empty() }

    /// Relay datagrams received on `host` to the guest's UDP `guest_port`, and the guest's
    /// answers back (QEMU's `hostfwd=udp:`).
    pub fn add_udp_forward(&mut self, host: SocketAddr, guest_port: u16) -> io::Result<()> {
        self.add_udp_forward_socket(UdpSocket::bind(host)?, guest_port)
    }

    /// `add_udp_forward` on an already bound socket (a `try_clone` of one bound for the whole run,
    /// as `add_forward_listener`).
    pub fn add_udp_forward_socket(&mut self, sock: UdpSocket, guest_port: u16) -> io::Result<()> {
        sock.set_nonblocking(true)?;
        let local_port = sock.local_addr()?.port();
        self.udp_forwards.push(UdpForward { sock, guest_port, local_port, peer: None });
        Ok(())
    }

    /// `auto_udp_forwards`: forward host 127.0.0.1:`guest_port` to the guest's `guest_port`, once.
    /// The oldest automatic forward goes when there are too many; a port the host has taken is
    /// skipped (the peer that was told about it then cannot reach it).
    pub fn auto_udp_forward(&mut self, guest_port: u16) {
        if self.udp_forwards.iter().any(|f| f.guest_port == guest_port) { return; }
        if self.auto_forwarded.len() >= MAX_AUTO_UDP {
            let old = self.auto_forwarded.remove(0);
            self.udp_forwards.retain(|f| f.guest_port != old);
        }
        match UdpSocket::bind(("127.0.0.1", guest_port)).and_then(|sock| self.add_udp_forward_socket(sock, guest_port)) {
            Ok(()) => {
                self.auto_forwarded.push(guest_port);
                if self.log { eprintln!("[nat] UDP 127.0.0.1:{guest_port} -> guest port {guest_port} (automatic)"); }
            }
            Err(e) => if self.log { eprintln!("[nat] UDP 127.0.0.1:{guest_port}: {e}; not forwarded"); },
        }
    }

    /// A datagram the guest sent to the gateway's `local_port`: an answer for a UDP forward's
    /// client. False when no forward has that port (the caller drops it).
    pub fn udp_forward_reply(&mut self, local_port: u16, payload: &[u8]) -> bool {
        self.last_poll = None; // the guest sent: the next poll acts on it at once
        let Some(f) = self.udp_forwards.iter().find(|f| f.local_port == local_port) else { return false };
        if let Some(peer) = f.peer {
            if f.sock.send_to(payload, peer).is_ok() { self.bytes_to_host += payload.len() as u64; }
        }
        true
    }

    /// Accept connections on `host` and relay them to the guest's TCP `guest_port`.
    pub fn add_forward(&mut self, host: SocketAddr, guest_port: u16) -> io::Result<()> {
        self.add_forward_listener(TcpListener::bind(host)?, guest_port)
    }

    /// Relay connections accepted on an already bound `listener` to the guest's TCP `guest_port`.
    /// A board whose machine is rebuilt on a guest reboot binds the port once and hands each new
    /// NAT a `try_clone` of it: binding again would fail while the old machine still holds it.
    pub fn add_forward_listener(&mut self, listener: TcpListener, guest_port: u16) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        self.forwards.push(Forward { listener, guest_port });
        Ok(())
    }

    /// New forwarded connections: the gateway opens a TCP connection to the guest.
    fn accept_forwards(&mut self, guest: ([u8; 6], [u8; 4]), gw_ip: [u8; 4], now_us: u64, out: &mut Vec<Vec<u8>>) {
        for f in 0..self.forwards.len() {
            while self.tcp.len() < MAX_FLOWS {
                let Ok((sock, peer)) = self.forwards[f].listener.accept() else { break };
                if sock.set_nonblocking(true).is_err() || sock.set_nodelay(true).is_err() { continue; }
                let port = self.next_fwd_port;
                self.next_fwd_port = if port == 65535 { 49152 } else { port + 1 };
                self.isn = self.isn.wrapping_add(0x10000);
                let guest_port = self.forwards[f].guest_port;
                let mut c = Tcp { guest_mac: guest.0, guest_ip: guest.1, guest_port, dst_ip: gw_ip, dst_port: port,
                    transport: Transport::Connected(sock), guest_write: GuestWrite::Open, host_closed: false,
                    our_seq: self.isn, guest_seq: 0, guest_window: WINDOW, to_host: VecDeque::new(), unacked: VecDeque::new(),
                    last_activity_us: now_us, inbound: true };
                if self.log { eprintln!("[nat] forward {peer} -> guest port {guest_port}"); }
                out.push(c.send(SYN, Vec::new(), now_us));
                self.tcp.push(c);
            }
        }
    }

    pub fn tcp_in(&mut self, gmac: &[u8; 6], gip: &[u8; 4], dip: &[u8; 4], seg: &[u8], now_us: u64) -> Vec<Vec<u8>> {
        self.last_poll = None; // the guest sent: the next poll acts on it at once
        self.tcp_in_with_connect(gmac, gip, dip, seg, now_us, connect)
    }

    #[allow(clippy::too_many_arguments, reason = "inject the connector without process-global state in admission tests")]
    fn tcp_in_with_connect(&mut self, gmac: &[u8; 6], gip: &[u8; 4], dip: &[u8; 4], seg: &[u8], now_us: u64,
                           connector: impl FnOnce(SocketAddr) -> Option<Receiver<io::Result<TcpStream>>>) -> Vec<Vec<u8>> {
        if seg.len() < 20 { return Vec::new(); }
        let off = ((seg[12] >> 4) as usize) * 4;
        if off < 20 || off > seg.len() { return Vec::new(); }
        let sport = u16::from_be_bytes([seg[0], seg[1]]);
        let dport = u16::from_be_bytes([seg[2], seg[3]]);
        let seq = u32::from_be_bytes(seg[4..8].try_into().unwrap());
        let ack = u32::from_be_bytes(seg[8..12].try_into().unwrap());
        let flags = seg[13];
        let data = &seg[off..];
        let window = u16::from_be_bytes([seg[14], seg[15]]);
        let idx = self.tcp.iter().position(|c| c.guest_ip == *gip && c.guest_port == sport && c.dst_port == dport && c.dst_ip == *dip);
        if flags & (SYN | ACK | RST) == SYN && idx.is_none() {
            if !self.outbound { self.tcp_refused += 1; return Vec::new(); }
            let evict = if self.tcp.len() >= MAX_FLOWS {
                // Finished flows remember final ACKs only while their bounded slots are spare.
                let Some(i) = self.tcp.iter().position(|c| matches!(c.transport, Transport::TimeWait | Transport::Closed)) else { return Vec::new() };
                Some(i)
            } else { None };
            let Some(pending) = connector(address(dip, dport)) else { return Vec::new() };
            if let Some(i) = evict { self.tcp.remove(i); }
            self.isn = self.isn.wrapping_add(0x10000);
            self.tcp.push(Tcp { guest_mac: *gmac, guest_ip: *gip, guest_port: sport, dst_ip: *dip, dst_port: dport,
                transport: Transport::Connecting(pending), guest_write: GuestWrite::Open, host_closed: false,
                our_seq: self.isn, guest_seq: seq.wrapping_add(1), guest_window: window,
                to_host: VecDeque::new(), unacked: VecDeque::new(), last_activity_us: now_us, inbound: false });
            if self.log { eprintln!("[nat] TCP {}:{} -> {}:{} connecting", ip(gip), sport, ip(dip), dport); }
            return Vec::new();
        }
        let Some(i) = idx else { return Vec::new() };
        let c = &mut self.tcp[i];
        c.last_activity_us = now_us;
        if flags & RST != 0 { c.transport = Transport::Closed; return Vec::new(); }
        if matches!(c.transport, Transport::TimeWait) {
            return if flags & FIN != 0 { vec![c.segment(ACK, &[], c.our_seq)] } else { Vec::new() };
        }
        if c.inbound && flags & (SYN | ACK) == SYN | ACK {
            // the guest accepted a forwarded connection: acknowledge its SYN
            if c.handshake_pending() {
                c.guest_seq = seq.wrapping_add(1);
                c.acknowledge(ack);
                c.guest_window = window;
                self.tcp_opened += 1;
            }
            return if c.handshake_pending() { Vec::new() } else { vec![c.segment(ACK, &[], c.our_seq)] };
        }
        if flags & SYN != 0 {
            return if c.handshake_pending() { vec![c.segment(SYN | ACK, &[], c.unacked[0].seq)] } else { Vec::new() };
        }
        if !matches!(c.transport, Transport::Connected(_)) { return Vec::new(); }
        if flags & ACK != 0 { c.acknowledge(ack); c.guest_window = window; }
        if c.handshake_pending() { return Vec::new(); }
        if !data.is_empty() || flags & FIN != 0 {
            c.accept(seq, data, flags & FIN != 0);
            return vec![c.segment(ACK, &[], c.our_seq)];
        }
        Vec::new()
    }

    /// Pump a bounded amount of host traffic, then retransmit and expire flows. `guest` (MAC
    /// and IP, once known) is where forwarded connections go; `gw_ip` is where they come from.
    pub fn poll(&mut self, now_us: u64, guest: Option<([u8; 6], [u8; 4])>, gw_ip: [u8; 4]) -> Vec<Vec<u8>> {
        if self.last_poll.is_some_and(|(t, us)| t.elapsed() < HOST_POLL_EVERY
            && now_us < us.saturating_add(HOST_POLL_EVERY.as_micros() as u64)) { return Vec::new(); }
        self.last_poll = Some((std::time::Instant::now(), now_us));
        let mut out = Vec::new();
        if let Some(g) = guest { self.accept_forwards(g, gw_ip, now_us, &mut out); }
        if let Some((gmac, gip)) = guest {
            let mut buf = [0; 2048];
            for f in &mut self.udp_forwards {
                for _ in 0..UDP_BATCH {
                    let Ok((n, peer)) = f.sock.recv_from(&mut buf) else { break };
                    if self.log && f.peer != Some(peer) { eprintln!("[nat] UDP forward {peer} -> guest port {}", f.guest_port); }
                    f.peer = Some(peer);
                    self.bytes_to_guest += n as u64;
                    let udp = udp_packet(&gw_ip, &gip, f.local_port, f.guest_port, &buf[..n]);
                    out.push(ethernet(&gmac, &GATEWAY_MAC, 0x0800, &ip_packet(17, &gw_ip, &gip, &udp)));
                }
            }
        }
        for c in &mut self.tcp {
            if c.closed() { continue; }
            if c.host_closed && c.guest_write == GuestWrite::Closed && c.unacked.is_empty()
                && matches!(c.transport, Transport::Connected(_)) {
                // Release the host socket but keep enough state to re-ACK a lost final ACK.
                c.transport = Transport::TimeWait;
                c.last_activity_us = now_us;
            }
            if let Transport::Connecting(rx) = &c.transport {
                let result = match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(TryRecvError::Disconnected) => Some(Err(ErrorKind::ConnectionAborted.into())),
                    Err(TryRecvError::Empty) => None,
                };
                match result {
                    Some(Ok(sock)) => {
                        c.transport = Transport::Connected(sock);
                        self.tcp_opened += 1;
                        if self.log { eprintln!("[nat] TCP {}:{} connected", ip(&c.dst_ip), c.dst_port); }
                        out.push(c.send(SYN | ACK, Vec::new(), now_us));
                    }
                    Some(Err(e)) => {
                        if self.log { eprintln!("[nat] TCP {}:{} failed: {}", ip(&c.dst_ip), c.dst_port, e); }
                        self.tcp_refused += 1;
                        out.push(c.segment(RST | ACK, &[], c.our_seq));
                        c.transport = Transport::Closed;
                    }
                    None => {}
                }
            }
            if matches!(c.transport, Transport::Connected(_)) && !c.handshake_pending() {
                let Transport::Connected(sock) = &mut c.transport else { unreachable!() };
                let queued = c.to_host.len();
                match flush_pending(sock, &mut c.to_host) {
                    Ok(n) => self.bytes_to_host += n as u64,
                    Err(_) => { out.push(c.segment(RST | ACK, &[], c.our_seq)); c.transport = Transport::Closed; continue; }
                }
                if c.guest_write == GuestWrite::Draining && c.to_host.is_empty() {
                    let _ = sock.shutdown(std::net::Shutdown::Write);
                    c.guest_write = GuestWrite::Closed;
                }
                if c.to_host.len() < queued { out.push(c.segment(ACK, &[], c.our_seq)); } // reopen the receive window
                // One byte at a zero window becomes a persist probe. The same retransmission
                // queue retries it, recovering even when the guest's window-update ACK is lost.
                let send_window = usize::from(c.guest_window.clamp(1, WINDOW));
                while !c.host_closed && c.in_flight() < send_window {
                    let room = send_window - c.in_flight();
                    let mut buf = [0; MSS];
                    let Transport::Connected(sock) = &mut c.transport else { break };
                    match sock.read(&mut buf[..room.min(MSS)]) {
                        Ok(0) => { c.host_closed = true; out.push(c.send(FIN | ACK, Vec::new(), now_us)); }
                        Ok(n) => {
                            if self.log { eprintln!("[nat] TCP {}:{} -> guest {} bytes (seq {})", ip(&c.dst_ip), c.dst_port, n, c.our_seq); }
                            self.bytes_to_guest += n as u64;
                            c.last_activity_us = now_us;
                            out.push(c.send(PSH | ACK, buf[..n].to_vec(), now_us));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => { out.push(c.segment(RST | ACK, &[], c.our_seq)); c.transport = Transport::Closed; break; }
                    }
                }
            }
            if let Some(frame) = c.retransmit(now_us) { out.push(frame); }
        }
        for flow in &mut self.udp {
            let mut buf = [0; 2048];
            let queued = std::mem::take(&mut flow.queued);
            for q in &queued {
                self.bytes_to_guest += q.len() as u64;
                flow.last_activity_us = now_us;
                let udp = udp_packet(&flow.reply_src, &flow.guest_ip, flow.dst_port, flow.guest_port, q);
                out.push(ethernet(&flow.guest_mac, &GATEWAY_MAC, 0x0800, &ip_packet(17, &flow.reply_src, &flow.guest_ip, &udp)));
            }
            for _ in 0..UDP_BATCH {
                let Ok(n) = flow.sock.recv(&mut buf) else { break };
                if self.log { eprintln!("[nat] UDP reply {} bytes -> guest port {}", n, flow.guest_port); }
                self.bytes_to_guest += n as u64;
                flow.last_activity_us = now_us;
                let udp = udp_packet(&flow.reply_src, &flow.guest_ip, flow.dst_port, flow.guest_port, &buf[..n]);
                out.push(ethernet(&flow.guest_mac, &GATEWAY_MAC, 0x0800, &ip_packet(17, &flow.reply_src, &flow.guest_ip, &udp)));
            }
        }
        self.tcp.retain(|c| {
            let timeout = if matches!(c.transport, Transport::TimeWait) { TIME_WAIT_US } else { IDLE_CLOSE_US };
            !c.closed() && now_us.wrapping_sub(c.last_activity_us) < timeout
        });
        self.udp.retain(|f| now_us.wrapping_sub(f.last_activity_us) < IDLE_CLOSE_US);
        out
    }
}

/// How long to wait for a DNS reply, and how long to stop waiting after one never came.
const DNS_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
const DNS_QUIET: std::time::Duration = std::time::Duration::from_secs(30);

/// Hold the emulator until a DNS reply is in (up to `DNS_WAIT`), so the guest sees the host
/// resolver answer at once. Idle guest time catches up with the wall clock in big steps (the
/// interpreter runs behind it), and a resolver that takes half a second (Tailscale's
/// 100.100.100.100, for one) would otherwise time out the guest's lookup before it answers.
/// The reply stays queued for `poll`. Returns whether a reply came; one that did not stops
/// the waiting for `DNS_QUIET`, so a dead resolver stalls the emulator once, not per query.
fn wait_for_reply(sock: &UdpSocket) -> bool {
    let got = sock.set_nonblocking(false).is_ok()
        && sock.set_read_timeout(Some(DNS_WAIT)).is_ok()
        && sock.peek(&mut [0u8; 2048]).is_ok();
    let _ = sock.set_nonblocking(true);
    got
}

fn host_resolver() -> [u8; 4] {
    if let Ok(conf) = std::fs::read_to_string("/etc/resolv.conf") {
        for line in conf.lines() {
            if let Some(rest) = line.trim().strip_prefix("nameserver ") {
                if let Ok(a) = rest.trim().parse::<Ipv4Addr>() { return a.octets(); }
            }
        }
    }
    [1, 1, 1, 1]
}

#[cfg(test)]
mod tests;
