use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sbc-emu"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn lists_support_honestly_and_rejects_before_opening_images() {
    let output = run(&["boards", "list"]);
    assert!(output.status.success());
    let listing = String::from_utf8(output.stdout).unwrap();
    assert!(listing
        .lines()
        .any(|l| l.starts_with("orangepi5") && l.contains("experimental")));
    assert!(listing
        .lines()
        .any(|l| l.starts_with("orangepi-one") && l.contains("experimental")));
    for board in ["pi4b", "pi3b", "pi5", "asimov-head", "orangepi5", "radxa-cm5", "asimov-mcb", "orangepi-one", "tinkerboard", "orangepi-rv", "visionfive2", "esp32s31", "jetson-nano"] {
        assert!(listing.lines().any(|l| l.split_whitespace().next() == Some(board)), "{board} missing: {listing}");
    }
    for (board, error) in [
        ("orangepi-pc", "unknown board"),
        ("typo", "unknown board"),
    ] {
        let output = run(&[
            "run",
            "--board",
            board,
            "--kernel",
            "/nonexistent/sbc-board-test-image",
        ]);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{stderr}");
        assert!(
            !stderr.contains("sbc-board-test-image"),
            "image was opened before board validation"
        );
    }
}

#[test]
fn default_and_explicit_pi_reach_the_same_adapter() {
    let default = run(&["run", "--kernel", "/nonexistent/sbc-board-test-image"]);
    assert_eq!(default.status.code(), Some(1));
    for selector in [vec!["--board", "pi4b"], vec!["--board=pi4b"]] {
        let mut args = vec!["run"];
        args.extend(selector);
        args.extend(["--kernel", "/nonexistent/sbc-board-test-image"]);
        let explicit = run(&args);
        assert_eq!(explicit.status.code(), default.status.code());
        assert_eq!(explicit.stderr, default.stderr);
    }
}

#[test]
fn malformed_selector_cannot_silently_boot_pi() {
    for args in [
        vec!["run", "--board"],
        vec!["run", "--board", "--kernel", "missing"],
        vec!["run", "--board="],
        vec!["run", "--board", "pi4b", "--board", "pi4b"],
    ] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("--board"));
    }
}

#[test]
fn initramfs_rejects_unknown_board_before_opening_busybox() {
    let output = run(&["mkinitramfs", "--board", "pi3", "--busybox", "/nonexistent/busybox", "-o", "/tmp/unused-sbc-initramfs"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unknown board"));
    assert!(!stderr.contains("/nonexistent/busybox"));
}

#[test]
fn radxa_cm5_refuses_the_orange_pi_5s_devices_before_opening_images() {
    for extra in [["--nvme", "/nonexistent/sbc-board-test-image"], ["--usb-drive", "/nonexistent/sbc-board-test-image"]] {
        let mut args = vec!["run", "--board", "radxa-cm5", "--kernel", "/nonexistent/sbc-board-test-kernel"];
        args.extend(extra);
        let output = run(&args);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("[radxa-cm5] unsupported option"), "{stderr}");
    }
    let output = run(&["run", "--board", "radxa-cm5"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("provide --kernel"));
    // the IO board's microSD slot is the CM5's own: --sd is taken (and its image opened)
    let output = run(&["run", "--board", "radxa-cm5", "--kernel", "/nonexistent/sbc-board-test-kernel", "--sd", "/nonexistent/sbc-board-test-image"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("unsupported option") && stderr.contains("No such file"), "{stderr}");
}

#[test]
fn asimov_head_has_the_codec_options_and_the_pi5_does_not() {
    let k = "/nonexistent/sbc-board-test-kernel";
    // --camera is a flag: the next argument is not its value
    let output = run(&["run", "--board", "asimov-head", "--camera"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("or --sd IMAGE, is required"));
    let output = run(&["run", "--board", "asimov-head", "--kernel", k, "--audio-in", "/nonexistent/sbc-board-test.wav"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("[asimov-head] /nonexistent/sbc-board-test.wav"), "{stderr}");
    // snapshots, but not with the USB camera (not in the format): refused before anything is opened
    for opt in ["--restore", "--snapshot"] {
        let stderr = String::from_utf8(run(&["run", "--board", "asimov-head", "--kernel", k, "--camera", opt, "x.snap"]).stderr).unwrap();
        assert!(stderr.contains("not with --camera") && !stderr.contains("sbc-board-test-kernel"), "{stderr}");
        let stderr = String::from_utf8(run(&["run", "--board", "asimov-head", "--kernel", k, opt, "x.snap"]).stderr).unwrap();
        assert!(stderr.contains("sbc-board-test-kernel"), "{stderr}");
    }
    // the pi5's own options pass (both thread modes, a card) and the kernel is opened
    let stderr = String::from_utf8(run(&["run", "--board", "asimov-head", "--kernel", k, "--dtb", "/nonexistent/sbc-board-test-dtb", "--threads", "multi", "--net", "none"]).stderr).unwrap();
    assert!(stderr.contains("sbc-board-test-kernel"), "{stderr}");
    for extra in [["--audio-in", "x.wav"], ["--camera-source", "v4l2:/dev/video0"]] {
        let mut args = vec!["run", "--board", "pi5", "--kernel", k];
        args.extend(extra);
        let stderr = String::from_utf8(run(&args).stderr).unwrap();
        assert!(stderr.contains("[pi5] unsupported option"), "{stderr}");
    }
}

#[test]
fn asimov_mcb_has_the_can_log_and_no_room_for_spi_loopbacks() {
    let output = run(&["run", "--board", "asimov-mcb", "--kernel", "/nonexistent/sbc-board-test-kernel", "--spi-loopback", "spi0.0"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("[asimov-mcb] unsupported option '--spi-loopback'"), "{stderr}");
    // --can-log is a flag: the next argument is not its value
    let output = run(&["run", "--board", "asimov-mcb", "--can-log"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("provide --kernel"));
    // and the CM5 alone has no CAN
    let output = run(&["run", "--board", "radxa-cm5", "--kernel", "/nonexistent/sbc-board-test-kernel", "--can-log"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("unsupported option '--can-log'"));
}

#[test]
fn asimov_mcb_lock_step_options_are_checked_before_booting() {
    let kernel = "/nonexistent/sbc-board-test-kernel";
    let err = |args: &[&str]| String::from_utf8(run(args).stderr).unwrap();
    assert!(err(&["run", "--board", "asimov-mcb", "--kernel", kernel, "--cosim", "127.0.0.1:1", "--threads", "multi"]).contains("one thread"));
    assert!(err(&["run", "--board", "radxa-cm5", "--kernel", kernel, "--cosim", "127.0.0.1:1"]).contains("unsupported option '--cosim'"));
}

#[test]
fn pi5_checks_the_rp1s_network_options_before_opening_images() {
    let k = "/nonexistent/sbc-board-test-kernel";
    // the RP1's Ethernet: --net as on the other boards, --hostfwd only with nat
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--net", "bogus"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("nat, local, none or lockstep") && !stderr.contains("sbc-board-test-kernel"), "{stderr}");
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--net", "local", "--hostfwd", "tcp::2222-:22"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("--hostfwd needs --net nat"));
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--hostfwd", "udp::2222-:22"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("expected tcp:"));
    // still not offered: a GPU, a screen
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--gpu", "probe"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("unsupported option"));
    // the options pass and the kernel is opened
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--dtb", "/nonexistent/sbc-board-test-dtb", "--net", "none"]);
    assert!(String::from_utf8(output.stderr).unwrap().contains("sbc-board-test-kernel"));
    // --usb-drive: the image is opened before the kernel is read
    let output = run(&["run", "--board", "pi5", "--kernel", k, "--usb-drive", "/nonexistent/sbc-board-test-stick.img"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr).unwrap().contains("[pi5] /nonexistent/sbc-board-test-stick.img"));
}

#[test]
fn net_lockstep_needs_a_lockstep_kernel() {
    // the port goes to a lock-step kernel's wire (docs/lockstep.md): without one it is refused
    for board in ["pi5", "asimov-head", "radxa-cm5", "asimov-mcb"] {
        let output = run(&["run", "--board", board, "--kernel", "/dev/null", "--net", "lockstep"]);
        assert_eq!(output.status.code(), Some(1), "{board}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("--net lockstep gives the Ethernet port to a lock-step kernel"), "{board}: {stderr}");
    }
}

#[test]
fn dynamixel_lockstep_needs_a_lockstep_kernel_and_no_host_links() {
    // the Microduck's servo bus on a lock-step kernel's wire: without a kernel it is refused,
    // and with one, the options that tie the board to the host's clock are
    let output = run(&["run", "--board", "microduck", "--kernel", "/dev/null", "--dynamixel", "lockstep"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--dynamixel lockstep gives the servo bus to a lock-step kernel"), "{stderr}");
    for extra in [&["--camera-feed", "tcp:127.0.0.1:1"][..], &["--uart4", "127.0.0.1:1"], &["--wifi", "ssid=duck", "--wifi-nat", "on"]] {
        let mut args = vec!["run", "--board", "microduck", "--kernel", "/dev/null", "--dynamixel", "lockstep", "--lockstep-replay", "/dev/null"];
        args.extend_from_slice(extra);
        let output = run(&args);
        assert_eq!(output.status.code(), Some(1), "{extra:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let opt = extra.iter().rev().find(|a| a.starts_with("--")).unwrap();
        assert!(stderr.contains(opt) && stderr.contains("lock-step"), "{extra:?}: {stderr}");
    }
}

#[test]
fn a_usb_drive_goes_with_net_lockstep_on_the_pi5_boards() {
    // a head booted from a stick on the lock-step wire: --usb-drive is not in the way of
    // --net lockstep (the stick is opened, then the run asks for its kernel)
    let stick = std::env::temp_dir().join(format!("sbc-board-test-stick-{}.img", std::process::id()));
    std::fs::write(&stick, vec![0u8; 512 * 64]).unwrap();
    for board in ["pi5", "asimov-head"] {
        let output = run(&["run", "--board", board, "--kernel", "/dev/null", "--usb-drive", stick.to_str().unwrap(), "--net", "lockstep"]);
        assert_eq!(output.status.code(), Some(1), "{board}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("--net lockstep gives the Ethernet port to a lock-step kernel"), "{board}: {stderr}");
    }
    std::fs::remove_file(&stick).unwrap();
}
