//! `lockstep.rs`'s unit tests (a file of their own: their JSON strings have unbalanced
//! brackets, which emu-core's `snap_skips` scanner would trip over inside a `mod tests` block).
use super::*;
use std::net::TcpListener;

fn temp(name: &str) -> String {
    std::env::temp_dir().join(format!("lockstep-test-{}-{name}.ndjson", std::process::id())).to_str().unwrap().to_owned()
}

const HELLO: &str = r#"{"type":"hello","proto":1,"id":1,"name":"mcb","seed":7,"args":{},"slice_ns":1000000,"t":0,"nodes":[{"id":1,"name":"mcb"},{"id":2,"name":"world"}]}"#;

/// A kernel on a socket that sends `script` (one line per message, after the hello) and
/// returns every line the node sent.
fn kernel(script: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    kernel_with(HELLO, script)
}

/// `kernel` with its own hello.
fn kernel_with(hello: &'static str, script: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("tcp:{}", l.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut w = s;
        let mut seen = Vec::new();
        writeln!(w, "{hello}").unwrap();
        let mut read = |seen: &mut Vec<String>| {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            seen.push(line.trim().to_owned());
        };
        read(&mut seen);
        for msg in script {
            writeln!(w, "{msg}").unwrap();
            if msg.contains(r#""type":"stop""#) {
                break;
            }
            read(&mut seen);
        }
        seen
    });
    (addr, h)
}

fn ports() -> Vec<Port> {
    vec![Port::new("can_a", "can"), Port::new(CONSOLE, "serial")]
}

#[test]
fn hello_is_answered_with_the_ports_and_signals() {
    let (addr, k) = kernel(vec![r#"{"type":"stop","t":0,"reason":"test"}"#.into()]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[IMU], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Stop("test".into()));
    let seen = k.join().unwrap();
    assert_eq!(seen[0], concat!(
        r#"{"type":"done","t":0,"wake":1000000,"out":[],"ports":[{"name":"can_a","kind":"can"},{"name":"console","kind":"serial"}],"#,
        r#""signals":{"in":[{"name":"imu","layout":["gx","gy","gz","ax","ay","az","temp"],"units":["rad/s","rad/s","rad/s","m/s2","m/s2","m/s2","degC"]}],"out":[]},"deterministic":true}"#));
    assert_eq!(ls.stopped.as_deref(), Some("test"));
}

#[test]
fn a_live_board_says_its_run_does_not_repeat() {
    let (addr, k) = kernel(vec![r#"{"type":"stop","t":0,"reason":"test"}"#.into()]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), live: true, ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Stop("test".into()));
    let seen = k.join().unwrap();
    assert!(seen[0].ends_with(r#""deterministic":false}"#), "{}", seen[0]);
}

#[test]
fn live_needs_a_kernel() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(refused(&args(&["--lockstep-replay", "x.ndjson", "--lockstep-live"])).unwrap_err().contains("--lockstep ADDR"));
    assert!(refused(&args(&["--lockstep", "tcp:127.0.0.1:1", "--lockstep-live"])).is_ok());
}

#[test]
fn a_step_delivers_inputs_at_their_time_and_answers_at_its_end() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[{"type":"frame","t":500000,"port":"can_a","kind":"can","can_id":5,"ext":true,"data":"0102"},{"type":"signal","t":0,"name":"imu","value":[0,0,0,0,0,9.81,25]}]}"#.into(),
        r#"{"type":"step","t":3000000,"in":[{"type":"serial","t":1000000,"port":"console","data":"6c730d"}]}"#.into(),
        r#"{"type":"stop","t":3000000,"reason":"completed"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[IMU], &[], 0).unwrap();
    // the first step: the signal is due at once, the frame stops the guest at 0.5 ms
    assert_eq!(ls.exchange(0, Some(0)).unwrap(), Next::Run);
    assert_eq!(ls.horizon(), 0);
    let due = ls.due(0);
    assert_eq!(due, vec![(0, Input::Signal { name: "imu".into(), value: vec![0.0, 0.0, 0.0, 0.0, 0.0, 9.81, 25.0] })]);
    assert_eq!(ls.horizon(), 500_000);
    assert!(ls.due(499_999).is_empty());
    assert_eq!(ls.due(500_000), vec![(500_000, Input::Frame { port: "can_a".into(), frame: CanFrame { id: 5, extended: true, rtr: false, fd: false, brs: false, data: vec![1, 2] } })]);
    assert_eq!(ls.horizon(), 1_000_000);
    // short of the step's end: nothing is sent
    assert_eq!(ls.exchange(999_999, None).unwrap(), Next::Run);
    // what the guest did, stamps inside the step
    ls.frame("can_a", 700_000, &CanFrame::new(0x17, false, &[0xaa]));
    ls.frame("can_a", 1_200_000, &CanFrame::new(0x18, false, &[]));
    ls.console(800_000, b"Linux\r\nlog");
    ls.script(900_000, "wait-serial Linux");
    // idle until 2.5 ms: the kernel may wake the node then
    assert_eq!(ls.exchange(1_000_000, Some(2_500_000)).unwrap(), Next::Run);
    assert_eq!(ls.horizon(), 1_000_000, "the serial input at the step's start");
    assert_eq!(ls.due(1_000_000).len(), 1);
    assert_eq!(ls.horizon(), 3_000_000);
    // busy at the end: wake one slice on
    assert_eq!(ls.exchange(3_000_000, Some(3_000_000)).unwrap(), Next::Stop("completed".into()));
    let seen = k.join().unwrap();
    assert_eq!(seen[1], concat!(r#"{"type":"done","t":1000000,"wake":2500000,"out":["#,
        r#"{"type":"frame","t":700000,"port":"can_a","kind":"can","can_id":23,"data":"aa"},"#,
        r#"{"type":"serial","t":800000,"port":"console","data":"4c696e75780d0a6c6f67"},"#,
        r#"{"type":"log","t":800000,"line":"Linux"},"#,
        r#"{"type":"script","t":900000,"step":"wait-serial Linux"},"#,
        // in time order: the frame sent past T is clamped to T, so it comes last
        r#"{"type":"frame","t":1000000,"port":"can_a","kind":"can","can_id":24,"data":""}]}"#));
    assert_eq!(seen[2], r#"{"type":"done","t":3000000,"wake":4000000,"out":[]}"#);
}

#[test]
fn late_inputs_are_delivered_at_once_and_counted() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[]}"#.into(),
        r#"{"type":"step","t":2000000,"in":[{"type":"frame","t":400000,"port":"can_a","can_id":1,"data":""}]}"#.into(),
        r#"{"type":"stop","t":2000000,"reason":"x"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    ls.exchange(0, None).unwrap();
    ls.exchange(1_000_000, None).unwrap();
    assert_eq!(ls.late, 1);
    assert_eq!(ls.due(1_000_000).len(), 1);
    ls.exchange(2_000_000, None).unwrap();
    k.join().unwrap();
}

#[test]
fn a_reset_keeps_the_kernels_clock() {
    let (addr, k) = kernel(vec![r#"{"type":"step","t":5000000,"in":[]}"#.into(), r#"{"type":"step","t":6000000,"in":[]}"#.into(), r#"{"type":"stop","t":6000000,"reason":"x"}"#.into()]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    ls.exchange(0, None).unwrap();
    ls.console(3_000_000, b"half");
    ls.reset(4_000_000, "guest");
    // the new machine's clock starts at 0: kernel time 4 ms (--audio-out's timeline follows it)
    assert_eq!(ls.horizon(), 1_000_000);
    assert_eq!(ls.kernel(500_000), 4_500_000);
    ls.frame("can_a", 500_000, &CanFrame::new(1, false, &[]));
    assert_eq!(ls.exchange(1_000_000, None).unwrap(), Next::Run);
    assert_eq!(ls.horizon(), 2_000_000);
    ls.exchange(2_000_000, None).unwrap();
    let seen = k.join().unwrap();
    assert!(seen[1].contains(r#"{"type":"log","t":4000000,"line":"half"},{"type":"reset","t":4000000,"cause":"guest"},{"type":"frame","t":4500000"#), "{}", seen[1]);
}

#[test]
fn a_restored_machine_maps_its_clock_to_the_kernels() {
    let (addr, k) = kernel(vec![r#"{"type":"step","t":1000000,"in":[]}"#.into(), r#"{"type":"stop","t":1000000,"reason":"x"}"#.into()]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 7_000_000_000).unwrap();
    ls.exchange(7_000_000_000, None).unwrap();
    assert_eq!(ls.horizon(), 7_001_000_000);
    ls.exchange(7_001_000_000, None).unwrap();
    k.join().unwrap();
}

/// A run against a kernel, recorded; the recording replays identically, and a guest that
/// does something else diverges at that done.
#[test]
fn record_and_replay() {
    let rec = temp("rec");
    let script = vec![
        r#"{"type":"step","t":1000000,"in":[{"type":"frame","t":0,"port":"can_a","can_id":9,"data":"01"}]}"#.to_owned(),
        r#"{"type":"step","t":2000000,"in":[]}"#.to_owned(),
        r#"{"type":"stop","t":2000000,"reason":"completed"}"#.to_owned(),
    ];
    let guest = |ls: &mut Lockstep, id: u32| {
        ls.exchange(0, None).unwrap();
        assert_eq!(ls.due(0).len(), 1);
        ls.frame("can_a", 600_000, &CanFrame::new(id, false, &[1]));
        ls.exchange(1_000_000, None).unwrap();
        ls.console(1_500_000, b"ok\n");
        assert_eq!(ls.exchange(2_000_000, None).unwrap(), Next::Stop("completed".into()));
        ls.report("test");
    };
    let (addr, k) = kernel(script);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), record: Some(rec.clone()), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    guest(&mut ls, 0x10);
    drop(ls);
    k.join().unwrap();
    let recorded = std::fs::read_to_string(&rec).unwrap();
    assert_eq!(recorded.lines().count(), 7, "{recorded}");
    let mut r = Lockstep::start(&Options { replay: Some(rec.clone()), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    guest(&mut r, 0x10);
    assert_eq!(r.diverged, None);
    let mut r = Lockstep::start(&Options { replay: Some(rec.clone()), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    guest(&mut r, 0x11);
    assert!(r.diverged.as_deref().is_some_and(|d| d.starts_with("done #2 (t=1000000 ns)")), "{:?}", r.diverged);
    // a kernel's session file, with the node's name
    let session = temp("session");
    let mut text = String::new();
    for line in recorded.lines() {
        let dir = if line.contains(r#""type":"done""#) { "in" } else { "out" };
        text += &format!("{{\"dir\":\"{dir}\",\"node\":\"mcb\",{}\n", &line[1..]);
        text += &format!("{{\"dir\":\"{dir}\",\"node\":\"world\",{}\n", &line[1..]);
    }
    std::fs::write(&session, text).unwrap();
    assert!(Lockstep::start(&Options { replay: Some(session.clone()), ..Default::default() }, &ports(), &[], &[], 0).is_err_and(|e| e.contains("FILE#NODE")));
    let mut r = Lockstep::start(&Options { replay: Some(format!("{session}#mcb")), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    guest(&mut r, 0x10);
    assert_eq!(r.diverged, None);
    std::fs::remove_file(rec).unwrap();
    std::fs::remove_file(session).unwrap();
}

#[test]
fn a_finished_guest_answers_quietly_until_stop() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[]}"#.into(),
        r#"{"type":"step","t":9000000,"in":[{"type":"frame","t":8000000,"port":"can_a","can_id":1,"data":""}]}"#.into(),
        r#"{"type":"stop","t":9000000,"reason":"completed"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    ls.exchange(0, None).unwrap();
    ls.console(500_000, b"Power down");
    ls.finish_quiet().unwrap();
    assert_eq!(ls.dropped, 1);
    let seen = k.join().unwrap();
    assert_eq!(seen[1], r#"{"type":"done","t":1000000,"wake":null,"out":[{"type":"serial","t":500000,"port":"console","data":"506f77657220646f776e"},{"type":"log","t":1000000,"line":"Power down"}]}"#);
    assert_eq!(seen[2], r#"{"type":"done","t":9000000,"wake":null,"out":[]}"#);
}

#[test]
fn inputs_parse_and_bad_ones_are_refused() {
    let j = |s: &str| Json::parse(s).unwrap();
    assert_eq!(parse_input(&j(r#"{"type":"signal","t":3,"name":"speed","value":1.5}"#)), Some((3, Input::Signal { name: "speed".into(), value: vec![1.5] })));
    assert_eq!(parse_input(&j(r#"{"type":"serial","t":3,"port":"console","data":"0a"}"#)), Some((3, Input::Serial { port: "console".into(), data: vec![10], t_end: None })));
    assert_eq!(parse_input(&j(r#"{"type":"serial","t":3,"port":"dynamixel","data":"0a0b","t_end":23}"#)), Some((3, Input::Serial { port: "dynamixel".into(), data: vec![10, 11], t_end: Some(23) })));
    for bad in [r#"{"type":"frame","t":1,"port":"p","kind":"eth","data":""}"#, r#"{"type":"frame","t":1,"port":"p","kind":"eth","data":"0102"}"#, r#"{"type":"frame","t":1,"port":"p","kind":"lin","data":"00"}"#, r#"{"type":"serial","t":1,"port":"p","data":"0"}"#, r#"{"type":"signal","name":"x","value":1}"#, r#"{"type":"tx","t":1}"#] {
        assert_eq!(parse_input(&j(bad)), None, "{bad}");
    }
    let f = CanFrame { id: 0x1234_5678, extended: true, rtr: false, fd: true, brs: true, data: vec![1, 2, 0xff] };
    let e = frame_event("can_bms", 42, &f);
    assert_eq!(e, r#"{"type":"frame","t":42,"port":"can_bms","kind":"can","can_id":305419896,"ext":true,"fd":true,"brs":true,"data":"0102ff"}"#);
    assert_eq!(parse_input(&j(&e)), Some((42, Input::Frame { port: "can_bms".into(), frame: f })));
}

#[test]
fn host_clock_options_are_refused() {
    let args = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    assert!(refused(&args("sbc-emu run --lockstep tcp:h:1 --script s.txt --max-insns 5")).is_ok());
    for bad in ["--gdb 1234", "--vnc :1", "--timeout 5", "--fast-time", "--threads multi", "--cosim h:1", "--camera-source avfoundation:0"] {
        assert!(refused(&args(&format!("sbc-emu run --lockstep tcp:h:1 {bad}"))).is_err(), "{bad}");
    }
    assert!(refused(&args("sbc-emu run --lockstep-record f")).is_err());
    assert!(connect("nowhere").is_err());
}

#[test]
fn session_lines_lose_their_session_fields() {
    let j = Json::parse(r#"{"dir":"out","node":"mcb","type":"step","t":5,"in":[{"type":"signal","t":5,"name":"imu","value":[0.5,-1]}]}"#).unwrap();
    assert_eq!(without_session_fields(&j), r#"{"type":"step","t":5,"in":[{"type":"signal","t":5,"name":"imu","value":[0.5,-1]}]}"#);
    assert!(same(&j, &Json::parse(r#"{"type":"step","t":5,"in":[{"type":"signal","t":5,"name":"imu","value":[0.5,-1]}]}"#).unwrap()));
    assert!(!same(&j, &Json::parse(r#"{"type":"step","t":6,"in":[]}"#).unwrap()));
}

#[test]
fn ethernet_frames_go_both_ways_whole() {
    // a broadcast ARP request, 42 bytes: the whole L2 frame, no FCS
    let arp = "ffffffffffff02000000000108060001080006040001020000000001c0a80001000000000000c0a80002";
    let (addr, k) = kernel(vec![
        format!(r#"{{"type":"step","t":1000000,"in":[{{"type":"frame","t":250000,"port":"eth0","kind":"eth","data":"{arp}"}}]}}"#),
        r#"{"type":"stop","t":1000000,"reason":"x"}"#.into(),
    ]);
    let ports = vec![Port::new("eth0", "eth"), Port::new(CONSOLE, "serial")];
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports, &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Run);
    // the frame stops the guest at its time and is handed over whole
    assert_eq!(ls.horizon(), 250_000);
    assert!(ls.due(249_999).is_empty());
    let frame = unhex(arp).unwrap();
    assert_eq!(ls.due(250_000), vec![(250_000, Input::Eth { port: "eth0".into(), data: frame.clone() })]);
    // the answer goes out stamped when the MAC sent it (one past T is clamped to T)
    ls.eth_frame("eth0", 600_000, &frame);
    ls.eth_frame("eth0", 1_000_500, &frame[..14]);
    assert_eq!(ls.exchange(1_000_000, None).unwrap(), Next::Stop("x".into()));
    let seen = k.join().unwrap();
    assert!(seen[0].contains(r#""ports":[{"name":"eth0","kind":"eth"},{"name":"console","kind":"serial"}]"#), "{}", seen[0]);
    assert_eq!(seen[1], format!(concat!(r#"{{"type":"done","t":1000000,"wake":2000000,"out":["#,
        r#"{{"type":"frame","t":600000,"port":"eth0","kind":"eth","data":"{}"}},"#,
        r#"{{"type":"frame","t":1000000,"port":"eth0","kind":"eth","data":"{}"}}]}}"#), arp, &arp[..28]));
    assert_eq!(ls.frames_out, 2);
    // an event read back is the same frame
    let j = Json::parse(&eth_event("eth0", 7, &frame)).unwrap();
    assert_eq!(parse_input(&j), Some((7, Input::Eth { port: "eth0".into(), data: frame })));
}

/// A servo bus's bytes leave one at a time: a burst of them is one `serial` event stamped with
/// its first byte's time, a gap starts the next, and a burst ends with its step. Bytes the
/// kernel delivers carry the time their last one is in (`t_end`).
#[test]
fn serial_bytes_go_out_as_one_event_per_burst() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[{"type":"serial","t":100000,"port":"dynamixel","data":"ffff","t_end":120000}]}"#.into(),
        r#"{"type":"step","t":2000000,"in":[]}"#.into(),
        r#"{"type":"stop","t":2000000,"reason":"x"}"#.into(),
    ]);
    let ports = vec![Port::new("dynamixel", "serial"), Port::new(CONSOLE, "serial")];
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports, &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Run);
    assert_eq!(ls.due(100_000), vec![(100_000, Input::Serial { port: "dynamixel".into(), data: vec![0xff, 0xff], t_end: Some(120_000) })]);
    // three bytes 10 µs apart, then a pause past the gap and two more, the last one at T
    for (i, t) in [300_000u64, 310_000, 320_000].into_iter().enumerate() { ls.serial("dynamixel", t, &[i as u8]); }
    ls.serial("dynamixel", 400_000, &[0xaa]);
    ls.serial("dynamixel", 999_000, &[0xbb]);
    assert_eq!(ls.exchange(1_000_000, None).unwrap(), Next::Run);
    // a burst still going at the step's end is cut there: what follows is the next step's
    ls.serial("dynamixel", 1_000_000, &[0xcc]);
    assert_eq!(ls.exchange(2_000_000, None).unwrap(), Next::Stop("x".into()));
    let seen = k.join().unwrap();
    assert_eq!(seen[1], concat!(r#"{"type":"done","t":1000000,"wake":2000000,"out":["#,
        r#"{"type":"serial","t":300000,"port":"dynamixel","data":"000102"},"#,
        r#"{"type":"serial","t":400000,"port":"dynamixel","data":"aa"},"#,
        r#"{"type":"serial","t":999000,"port":"dynamixel","data":"bb"}]}"#));
    assert_eq!(seen[2], r#"{"type":"done","t":2000000,"wake":3000000,"out":[{"type":"serial","t":1000000,"port":"dynamixel","data":"cc"}]}"#);
}

/// A kernel's huge slice (or a step near the end of time) saturates the node's `wake` instead
/// of overflowing.
#[test]
fn a_huge_slice_does_not_overflow() {
    const BIG: &str = r#"{"type":"hello","proto":1,"t":0,"slice_ns":18446744073709551615}"#;
    let (addr, k) = kernel_with(BIG, vec![
        r#"{"type":"step","t":18446744073709551000,"in":[]}"#.into(),
        r#"{"type":"stop","t":18446744073709551000,"reason":"test"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Run);
    assert_eq!(ls.exchange(u64::MAX, None).unwrap(), Next::Stop("test".into()));
    let seen = k.join().unwrap();
    assert!(seen[0].contains(r#""wake":18446744073709551615"#), "{}", seen[0]);
    assert!(seen[1].contains(r#""t":18446744073709551000,"wake":18446744073709551615"#), "{}", seen[1]);
}

/// The Asimov 1 head: the hello declares the button in and the LED and buzzer out; a change
/// goes out as a `signal` event in time order with the step's other outputs.
#[test]
fn the_heads_signals_are_declared_and_sent() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[]}"#.into(),
        r#"{"type":"stop","t":1000000,"reason":"test"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[BUTTON], &HEAD_OUT, 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Run);
    ls.console(600_000, b"x");
    ls.signal(300_000, "buzzer_hz", 2800.0);
    ls.signal(700_000, "led", 1.0);
    assert_eq!(ls.exchange(1_000_000, None).unwrap(), Next::Stop("test".into()));
    let seen = k.join().unwrap();
    assert!(seen[0].contains(concat!(
        r#""signals":{"in":[{"name":"button","layout":["pressed"],"units":["bool"]}],"#,
        r#""out":[{"name":"led","layout":["on"],"units":["bool"]},{"name":"buzzer","layout":["level"],"units":["bool"]},{"name":"buzzer_hz","layout":["hz"],"units":["Hz"]}]}"#)), "{}", seen[0]);
    assert_eq!(seen[1], concat!(
        r#"{"type":"done","t":1000000,"wake":2000000,"out":[{"type":"signal","t":300000,"name":"buzzer_hz","value":2800},"#,
        r#"{"type":"serial","t":600000,"port":"console","data":"78"},{"type":"signal","t":700000,"name":"led","value":1}]}"#));
}

/// The head's `button` signal presses the HAT's button (GPIO4 low); a plain Pi 5 has none.
#[test]
fn the_button_signal_presses_the_heads_button() {
    use crate::serial_board::SerialBoard;
    let mut m = bcm2712::Machine::new(64 << 20, 1);
    assert!(m.lockstep_signals_in().is_empty() && m.lockstep_signals_out().is_empty());
    assert!(m.signal_in(0, "button", &[1.0]).is_err());
    m.wire_asimov_head();
    assert_eq!(m.lockstep_signals_in(), vec![BUTTON]);
    assert_eq!(m.lockstep_signals_out(), HEAD_OUT.to_vec());
    assert!(m.soc.pcie.rp1.gpio.pad_level(4), "released: the pull-up");
    m.signal_in(0, "button", &[1.0]).unwrap();
    assert!(!m.soc.pcie.rp1.gpio.pad_level(4), "pressed: low");
    m.signal_in(0, "button", &[0.0]).unwrap();
    assert!(m.soc.pcie.rp1.gpio.pad_level(4));
    assert!(m.signal_in(0, "button", &[1.0, 0.0]).is_err());
    assert!(m.signal_in(0, "imu", &[0.0; 7]).is_err());
}

/// What the run loop sends for the head's GPIO events.
#[test]
fn gpio_events_become_signals() {
    use crate::serial_board::{GpioChange, GpioEvent};
    let ev = |name, change| GpioEvent { t: 0, pin: "GPIO27".into(), name, change };
    assert_eq!(ev("led", GpioChange::Level(true)).signal(), ("led".into(), 1.0));
    assert_eq!(ev("buzzer", GpioChange::Tone(2800)).signal(), ("buzzer_hz".into(), 2800.0));
    assert_eq!(ev("buzzer", GpioChange::Tone(0)).signal(), ("buzzer_hz".into(), 0.0));
}

#[test]
fn a_running_guest_past_the_step_end_asks_for_the_next_slice() {
    // A step overshoots its end by a few ns while a core runs; the guest's wake is then its own
    // clock, just past the boundary. That asks for the next slice, not a round a few ns long.
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[]}"#.into(),
        r#"{"type":"step","t":2000000,"in":[]}"#.into(),
        r#"{"type":"stop","t":2000000,"reason":"completed"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, Some(0)).unwrap(), Next::Run);
    assert_eq!(ls.exchange(1_000_003, Some(1_000_003)).unwrap(), Next::Run);
    // idle with a timer inside the next slice: that deadline stands
    assert_eq!(ls.exchange(2_000_002, Some(2_400_000)).unwrap(), Next::Stop("completed".into()));
    let seen = k.join().unwrap();
    assert!(seen[1].starts_with(r#"{"type":"done","t":1000000,"wake":2000000,"#), "{}", seen[1]);
    assert!(seen[2].starts_with(r#"{"type":"done","t":2000000,"wake":2400000,"#), "{}", seen[2]);
}

// ---- the fast path (FAST_PATH.md)

fn le_rec(out: &mut Vec<u8>, kind: u16, n: u16, body: &[u8]) {
    let len = 8 + body.len();
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + ((len + 7) & !7) - len, 0);
}

#[test]
fn fast_path_records_decode_and_encode() {
    use crate::lockstep_fast::*;
    // a step to 2 ms with a CAN frame on port 1, the imu signal and console bytes
    let mut step = Vec::new();
    le_rec(&mut step, STEP, 3, &2_000_000u64.to_le_bytes());
    let mut fr = Vec::new();
    fr.extend_from_slice(&1_500_000u64.to_le_bytes());
    fr.extend_from_slice(&1u16.to_le_bytes());
    fr.extend_from_slice(&[1, 0]); // ext, can
    fr.extend_from_slice(&0x17u32.to_le_bytes());
    fr.extend_from_slice(&2u32.to_le_bytes());
    fr.extend_from_slice(&[0xaa, 0xbb]);
    le_rec(&mut step, FRAME, 0, &fr);
    let mut sg = Vec::new();
    sg.extend_from_slice(&1_000_000u64.to_le_bytes());
    sg.extend_from_slice(&0u16.to_le_bytes());
    sg.extend_from_slice(&0u16.to_le_bytes());
    sg.extend_from_slice(&2u32.to_le_bytes());
    sg.extend_from_slice(&0.5f64.to_le_bytes());
    sg.extend_from_slice(&9.81f64.to_le_bytes());
    le_rec(&mut step, SIGNAL, 0, &sg);
    let mut se = Vec::new();
    se.extend_from_slice(&1_200_000u64.to_le_bytes());
    se.extend_from_slice(&u64::MAX.to_le_bytes());
    se.extend_from_slice(&0u16.to_le_bytes());
    se.extend_from_slice(&0u16.to_le_bytes());
    se.extend_from_slice(&3u32.to_le_bytes());
    se.extend_from_slice(b"ls\r");
    le_rec(&mut step, SERIAL, 0, &se);
    let ports = vec![CONSOLE.to_owned(), "can_a".to_owned()];
    let m = decode(&step, &ports, &["imu".to_owned()]).unwrap();
    assert_eq!(m, Msg::Step { t: 2_000_000, inputs: vec![
        (1_500_000, Input::Frame { port: "can_a".into(), frame: CanFrame { id: 0x17, extended: true, rtr: false, fd: false, brs: false, data: vec![0xaa, 0xbb] } }),
        (1_000_000, Input::Signal { name: "imu".into(), value: vec![0.5, 9.81] }),
        (1_200_000, Input::Serial { port: CONSOLE.into(), data: b"ls\r".to_vec(), t_end: None }),
    ] });
    // stop
    let mut stop = Vec::new();
    let mut b = 3_000_000u64.to_le_bytes().to_vec();
    b.extend_from_slice(br#""completed""#);
    le_rec(&mut stop, STOP, 0, &b);
    assert_eq!(decode(&stop, &ports, &[]).unwrap(), Msg::Stop { t: 3_000_000, reason: "completed".into() });
    // a done: header + t + wake, a CAN frame record, a JSON record
    let f = CanFrame::new(0x18, false, &[1, 2, 3]);
    let log = r#"{"type":"log","t":2000000,"line":"x"}"#;
    let mut out = Vec::new();
    encode_done(&mut out, 2_000_000, None, &[Out::Can { t: 1_900_000, port: "can_a", frame: &f }, Out::Json(log)], &ports);
    assert_eq!(&out[..8], &[24, 0, 0, 0, DONE as u8, 0, 2, 0]);
    assert_eq!(u64::from_le_bytes(out[8..16].try_into().unwrap()), 2_000_000);
    assert_eq!(u64::from_le_bytes(out[16..24].try_into().unwrap()), u64::MAX);
    // the frame record: 8 + 8 + 2 + 2 + 4 + 4 + 3 = 31 bytes, padded to 32
    assert_eq!(&out[24..32], &[31, 0, 0, 0, FRAME as u8, 0, 0, 0]);
    assert_eq!(&out[40..42], &1u16.to_le_bytes());
    assert_eq!(&out[42..44], &[0, 0]);
    assert_eq!(&out[44..48], &0x18u32.to_le_bytes());
    assert_eq!(&out[52..55], &[1, 2, 3]);
    assert_eq!(&out[56..64], &[(8 + log.len()) as u8, 0, 0, 0, JSON as u8, 0, 0, 0]);
    assert_eq!(&out[64..64 + log.len()], log.as_bytes());
    assert_eq!(out.len() % 8, 0);
}

#[cfg(unix)]
#[test]
fn fast_path_handshake_then_records_over_the_ring() {
    use crate::lockstep_fast::*;
    use std::io::Read;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
    const RB: usize = 4096;
    let path = temp("ring");
    let mut file = vec![0u8; 256 + 2 * RB];
    file[..8].copy_from_slice(MAGIC);
    file[8..12].copy_from_slice(&LAYOUT.to_le_bytes());
    file[12..16].copy_from_slice(&(RB as u32).to_le_bytes());
    std::fs::write(&path, &file).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("tcp:{}", l.local_addr().unwrap());
    let ring_path = path.clone();
    let k = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut w = s;
        let mut line = String::new();
        writeln!(w, r#"{{"type":"hello","proto":1,"id":1,"name":"mcb","seed":0,"args":{{}},"slice_ns":1000000,"t":0,"nodes":[],"fast":{{"layouts":[1],"transports":["shm"]}}}}"#).unwrap();
        r.read_line(&mut line).unwrap();
        let hello_done = line.clone();
        writeln!(w, r#"{{"type":"step","t":1000000,"in":[],"fast":{{"layout":1,"shm":"{ring_path}","ports":["can_a","console"],"signals_in":[],"signals_out":[]}}}}"#).unwrap();
        line.clear();
        r.read_line(&mut line).unwrap();
        let first_done = line.clone();
        // the next step by the ring: map the file the simple way (a second mapping of the same file)
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&ring_path).unwrap();
        let map = unsafe { libc_mmap(&f) };
        let mut step = Vec::new();
        le_rec(&mut step, STEP, 0, &2_000_000u64.to_le_bytes());
        unsafe { std::ptr::copy_nonoverlapping(step.as_ptr(), map.add(256), step.len()) };
        let head_kn = unsafe { &*(map.add(64) as *const AtomicU64) };
        let head_nk = unsafe { &*(map.add(128) as *const AtomicU64) };
        let sleeping = |i: usize| unsafe { &*(map.add(192 + 4 * i) as *const AtomicU32) };
        head_kn.store(step.len() as u64, SeqCst);
        if sleeping(1).swap(0, SeqCst) == 1 { w.write_all(&[0]).unwrap(); }
        // the done comes back by the ring (wait for it: spin, then the doorbell)
        let n = loop {
            let n = head_nk.load(SeqCst);
            if n != 0 { break n as usize; }
            sleeping(0).store(1, SeqCst);
            let n = head_nk.load(SeqCst);
            if n != 0 { sleeping(0).store(0, SeqCst); break n as usize; }
            let mut b = [0u8; 1];
            r.read_exact(&mut b).unwrap();
        };
        let done = unsafe { std::slice::from_raw_parts(map.add(256 + RB), n) }.to_vec();
        head_nk.store(0, SeqCst);
        // stop by the ring
        let mut stop = Vec::new();
        let mut b = 2_000_000u64.to_le_bytes().to_vec();
        b.extend_from_slice(br#""completed""#);
        le_rec(&mut stop, STOP, 0, &b);
        unsafe { std::ptr::copy_nonoverlapping(stop.as_ptr(), map.add(256), stop.len()) };
        head_kn.store(stop.len() as u64, SeqCst);
        if sleeping(1).swap(0, SeqCst) == 1 { w.write_all(&[0]).unwrap(); }
        (hello_done, first_done, done)
    });
    let rec = temp("fastrec");
    let mut ls = Lockstep::start(&Options { connect: Some(addr), record: Some(rec.clone()), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, None).unwrap(), Next::Run);
    // the first step's done is JSON; the step after it comes by the ring
    ls.frame("can_a", 1_500_000, &CanFrame::new(0x17, false, &[0xaa]));
    assert_eq!(ls.exchange(1_000_000, None).unwrap(), Next::Run);
    ls.frame("can_a", 1_700_000, &CanFrame::new(0x18, true, &[1, 2]));
    assert_eq!(ls.exchange(2_000_000, Some(3_500_000)).unwrap(), Next::Stop("completed".into()));
    let (hello_done, first_done, done) = k.join().unwrap();
    assert!(hello_done.trim_end().ends_with(r#""deterministic":true,"fast":{"layout":1,"transport":"shm"}}"#), "{hello_done}");
    assert!(first_done.starts_with(r#"{"type":"done","t":1000000,"wake":2000000,"out":[{"type":"frame","t":1000000,"port":"can_a","kind":"can","can_id":23,"data":"aa"}]}"#), "{first_done}");
    assert_eq!(&done[..8], &[24, 0, 0, 0, DONE as u8, 0, 1, 0]);
    assert_eq!(u64::from_le_bytes(done[8..16].try_into().unwrap()), 2_000_000);
    assert_eq!(u64::from_le_bytes(done[16..24].try_into().unwrap()), 3_500_000);
    // the frame record: 8 + t 8 + port 2 + flags 1 + kind 1 + id 4 + len 4 + data 2 = 30 bytes
    assert_eq!(&done[24..32], &[30, 0, 0, 0, FRAME as u8, 0, 0, 0]);
    assert_eq!(u64::from_le_bytes(done[32..40].try_into().unwrap()), 1_700_000);
    assert_eq!(&done[40..44], &[0, 0, 1, 0], "port 0 (can_a), ext, CAN");
    assert_eq!(&done[44..48], &0x18u32.to_le_bytes());
    assert_eq!(&done[52..54], &[1, 2]);
    // the node's recording is the JSON run's (no `fast` in its hello done) and replays identical
    ls.report("t");
    drop(ls);
    let text = std::fs::read_to_string(&rec).unwrap();
    assert!(!text.lines().nth(1).unwrap().contains(r#""fast""#), "{text}");
    assert!(text.contains(r#"{"type":"done","t":2000000,"wake":3500000,"out":[{"type":"frame","t":1700000,"port":"can_a","kind":"can","can_id":24,"ext":true,"data":"0102"}]}"#), "{text}");
    let mut r = Lockstep::start(&Options { replay: Some(rec.clone()), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(r.exchange(0, None).unwrap(), Next::Run);
    r.frame("can_a", 1_500_000, &CanFrame::new(0x17, false, &[0xaa]));
    assert_eq!(r.exchange(1_000_000, None).unwrap(), Next::Run);
    r.frame("can_a", 1_700_000, &CanFrame::new(0x18, true, &[1, 2]));
    assert_eq!(r.exchange(2_000_000, Some(3_500_000)).unwrap(), Next::Stop("completed".into()));
    assert_eq!(r.diverged, None);
    let _ = std::fs::remove_file(&rec);
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
unsafe fn libc_mmap(f: &std::fs::File) -> *mut u8 {
    use std::os::unix::io::AsRawFd;
    unsafe extern "C" { fn mmap(a: *mut std::ffi::c_void, l: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut std::ffi::c_void; }
    let len = f.metadata().unwrap().len() as usize;
    unsafe { mmap(std::ptr::null_mut(), len, 3, 1, f.as_raw_fd(), 0) as *mut u8 }
}

/// A `snapshot` between steps: `exchange` hands its path to the run loop, which saves and
/// answers with `snapshot_saved` (a done at the step's end with `saved`, or `error`); then the
/// next message comes as before. A snapshot at another time than where the node stands is an error.
#[test]
fn a_snapshot_between_steps_is_handed_to_the_run_loop_and_answered() {
    let (addr, k) = kernel(vec![
        r#"{"type":"step","t":1000000,"in":[]}"#.into(),
        r#"{"type":"snapshot","t":1000000,"path":"/tmp/x/mcb.snap"}"#.into(),
        r#"{"type":"snapshot","t":1000000,"path":"/tmp/x/mcb.snap"}"#.into(),
        r#"{"type":"step","t":2000000,"in":[]}"#.into(),
        r#"{"type":"snapshot","t":5,"path":"/tmp/x/mcb.snap"}"#.into(),
    ]);
    let mut ls = Lockstep::start(&Options { connect: Some(addr), ..Default::default() }, &ports(), &[], &[], 0).unwrap();
    assert_eq!(ls.exchange(0, Some(0)).unwrap(), Next::Run);
    assert_eq!(ls.exchange(1_000_000, Some(1_500_000)).unwrap(), Next::Snapshot("/tmp/x/mcb.snap".into()));
    ls.snapshot_saved(Ok("/tmp/x/mcb.snap")).unwrap();
    assert_eq!(ls.exchange(1_000_000, Some(1_500_000)).unwrap(), Next::Snapshot("/tmp/x/mcb.snap".into()));
    ls.snapshot_saved(Err("the script has 2 steps to go".into())).unwrap();
    assert_eq!(ls.exchange(1_000_000, Some(1_500_000)).unwrap(), Next::Run);
    assert!(ls.exchange(2_000_000, None).unwrap_err().contains("stands at 2000000"));
    drop(ls);
    let seen = k.join().unwrap();
    assert_eq!(seen[1], r#"{"type":"done","t":1000000,"wake":1500000,"out":[]}"#);
    assert_eq!(seen[2], r#"{"type":"done","t":1000000,"saved":"/tmp/x/mcb.snap"}"#);
    assert_eq!(seen[3], r#"{"type":"done","t":1000000,"error":"the script has 2 steps to go"}"#);
}
