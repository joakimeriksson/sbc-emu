/// Known board identities. Recognition does not imply an implemented machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Board {
    #[default]
    Pi4,
    Pi3,
    Pi5,
    AsimovHead,
    OrangePi5,
    RadxaCm5,
    AsimovMcb,
    RadxaZero3,
    Microduck,
    OrangePiOne,
    TinkerBoard,
    OrangePiRv,
    VisionFive2,
    Esp32S31,
    JetsonNano,
    JetsonOrinNano,
}

impl Board {
    pub const ALL: [Self; 16] =
        [Self::Pi4, Self::Pi3, Self::Pi5, Self::AsimovHead, Self::OrangePi5, Self::RadxaCm5, Self::AsimovMcb, Self::RadxaZero3, Self::Microduck, Self::OrangePiOne, Self::TinkerBoard, Self::OrangePiRv, Self::VisionFive2, Self::Esp32S31, Self::JetsonNano, Self::JetsonOrinNano];

    pub fn id(self) -> &'static str {
        match self {
            Self::Pi4 => "pi4b",
            Self::Pi3 => "pi3b",
            Self::Pi5 => "pi5",
            Self::AsimovHead => "asimov-head",
            Self::OrangePi5 => "orangepi5",
            Self::RadxaCm5 => "radxa-cm5",
            Self::AsimovMcb => "asimov-mcb",
            Self::RadxaZero3 => "radxa-zero3",
            Self::Microduck => "microduck",
            Self::OrangePiOne => "orangepi-one",
            Self::TinkerBoard => "tinkerboard",
            Self::OrangePiRv => "orangepi-rv",
            Self::VisionFive2 => "visionfive2",
            Self::Esp32S31 => "esp32s31",
            Self::JetsonNano => "jetson-nano",
            Self::JetsonOrinNano => "jetson-orin-nano-4gb",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Pi4 => "Raspberry Pi 4 Model B / BCM2711 (4x Cortex-A72): Raspberry Pi OS and Ubuntu from SD; HDMI, USB, Ethernet, Wi-Fi, audio, V3D GPU",
            Self::Pi3 => "experimental: Raspberry Pi 3 Model B+ / BCM2837 (4x Cortex-A53): Raspberry Pi OS from SD, or a kernel and initramfs; serial console (--model 3b+|3b|3a+|zero2w)",
            Self::Pi5 => "experimental: Raspberry Pi 5 Model B / BCM2712 (4x Cortex-A76): Raspberry Pi OS from SD, or a kernel and its device tree; debug UART console, the RP1's Ethernet, USB and GPIO (no Wi-Fi or display yet)",
            Self::AsimovHead => "experimental: the Asimov 1 humanoid's head computer: a Raspberry Pi 5 with its HAT (button, LED, buzzer on the GPIO header) and the PCM2900C USB audio codec; Raspberry Pi OS from SD, or a kernel and its device tree",
            Self::OrangePi5 => "experimental: Orange Pi 5 / RK3588S (4x A76 + 4x A55): Armbian from SD, or a kernel and initramfs; HDMI, USB, NVMe, audio, Mali-G610 GPU",
            Self::RadxaCm5 => "experimental: Radxa CM5 / RK3588S2 (4x A76 + 4x A55) as a compute module: a kernel and initramfs; serial console, Ethernet",
            Self::AsimovMcb => "experimental: the Asimov 1 humanoid's motion control board: a Radxa CM5 with six MCP2518FD CAN controllers on SPI; a kernel and initramfs",
            Self::RadxaZero3 => "experimental: Radxa Zero 3W / RK3566 (4x Cortex-A55), Pollen Robotics' Microduck computer: Armbian from SD, or a kernel and initramfs; serial console, UART2 to the servo bus (--dynamixel HOST:PORT)",
            Self::Microduck => "experimental: Pollen Robotics' Microduck as it ships (Seeed's RK3566 board, face board V1.0): Pollen's own microduck_yocto image from its eMMC, RAUC slot A; serial console, UART3 to the servo bus (--dynamixel)",
            Self::OrangePiOne => "experimental: Orange Pi One / Allwinner H3 (4x Cortex-A7): Armbian from SD, or a kernel and initramfs; HDMI, USB, Ethernet, Mali-400 GPU",
            Self::TinkerBoard => "experimental: ASUS Tinker Board S / RK3288 (4x Cortex-A12): Armbian from SD or eMMC, or a kernel and initramfs; HDMI, Mali-T760 GPU",
            Self::OrangePiRv => "experimental: Orange Pi RV / StarFive JH7110 (4x RV64GC U74): U-Boot from SPI flash or SD to Ubuntu, or OpenSBI and a kernel; Ethernet, Wi-Fi, NVMe, PowerVR GPU",
            Self::VisionFive2 => "experimental: StarFive VisionFive 2 v1.3B / JH7110 (4x RV64GC U74): OpenSBI and a kernel, or U-Boot from SD; two Ethernet ports, USB 3.0, NVMe",
            Self::Esp32S31 => "experimental: ESP32-S31-Function-CoreBoard-1 (2x RV32IMAC): the mask ROM and Espressif's Linux flash image",
            Self::JetsonOrinNano => "experimental: NVIDIA Jetson Orin Nano 4GB / Tegra234 (6x Cortex-A78AE): direct Linux boot over serial",
            Self::JetsonNano => "experimental: NVIDIA Jetson Nano / Tegra X1 (4x Cortex-A57): a kernel and initramfs, Debian's root on the microSD card; Ethernet, USB, HDMI, Maxwell GPU",
        }
    }

    pub fn require_implemented(self) -> Result<(), String> {
        if matches!(self, Self::Pi4 | Self::Pi3 | Self::Pi5 | Self::AsimovHead | Self::OrangePi5 | Self::RadxaCm5 | Self::AsimovMcb | Self::RadxaZero3 | Self::Microduck | Self::OrangePiOne | Self::TinkerBoard | Self::OrangePiRv | Self::VisionFive2 | Self::Esp32S31 | Self::JetsonNano | Self::JetsonOrinNano) {
            Ok(())
        } else {
            Err(format!(
                "board '{}' is not implemented (see `sbc-emu boards list`)",
                self.id()
            ))
        }
    }

    /// Parse the board selector before opening images or other resources.
    /// Accept both --board ID and --board=ID; reject missing and repeated values.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut board = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let value = if arg == "--board" {
                Some(
                    args.next()
                        .filter(|s| !s.starts_with('-'))
                        .ok_or("--board requires a board ID")?
                        .as_str(),
                )
            } else {
                arg.strip_prefix("--board=")
            };
            if let Some(value) = value {
                if board.is_some() {
                    return Err("--board may only be specified once".into());
                }
                if value.is_empty() {
                    return Err("--board requires a board ID".into());
                }
                board = Some(value.parse()?);
            }
        }
        Ok(board.unwrap_or_default())
    }
}

impl std::str::FromStr for Board {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|b| b.id() == value)
            .ok_or_else(|| format!("unknown board '{value}' (see `sbc-emu boards list`)"))
    }
}
