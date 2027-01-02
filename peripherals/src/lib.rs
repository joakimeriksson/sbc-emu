//! Device models that are not tied to one SoC, shared by the board crates:
//!
//! | module | device | used by |
//! |---|---|---|
//! | `gic` | Arm GIC-400 (distributor and CPU interfaces, SGIs) | Allwinner H3, Rockchip RK3288 |
//! | `uart` | Synopsys DesignWare APB UART (16550-style) | Allwinner H3, Rockchip RK3288 |
//! | `i2c` | the device side of an I²C bus (`I2cDevice`, `RegisterPointer`) | every I²C controller model |
//! | `rk808` | Rockchip RK808 PMIC and RTC | Tinker Board |
//! | `act8846` | Active-Semi ACT8846 PMIC | not attached by a board yet |
//! | `syr82x` | Silergy SYR827/SYR828 regulators | not attached by a board yet |
//! | `hym8563` | Haoyu HYM8563 RTC | not attached by a board yet |
//! | `bcm43455` | Broadcom BCM43455 Wi-Fi on SDIO (brcmfmac): backplane, cores, TCM, SDPCM; an emulated FullMAC dongle in place of the firmware (scans, open and WPA2-PSK joins, Ethernet to a network); the dongle also serves `bcm4350` | no board puts it on SDIO now: the RK3288 (Tinker Board) keeps the SDIO0 hookup in `rockchip-rk3288/src/devices.rs` but inserts no card; its dongle runs on the Jetson Orin Nano through `bcm4350` |
//! | `bcm4350` | Broadcom BCM4350 Wi-Fi on PCIe (brcmfmac): configuration space, BAR0 backplane window, PCIe2 mailboxes, TCM; the `bcm43455` dongle behind msgbuf rings in place of the firmware | Jetson Orin Nano |
//! | `pci` | a PCI Express function's configuration space, the `Function` trait cards implement, bus mastering | `bcm4350`, `rtl8168` |
//! | `rtl8168` | Realtek RTL8111H Gigabit Ethernet (r8169 and Realtek's r8168): registers, PHY, rings, offloads, timer; `Rtl8111` puts it behind a PCI Express function with MSI and MSI-X | Jetson Nano, Jetson Orin Nano |
//! | `dw_hdmi` | Synopsys DesignWare HDMI TX with a connected monitor: IDs, hot plug, DDC and PHY I²C masters, interrupts; the EDID (`Mode`, `edid`, `EdidEeprom`) | Allwinner H3, Rockchip RK3288 |
//! | `pl330` | Arm DMA-330 DMA controller: the channel threads run the driver's microcode | Rockchip RK3288 (audio) |
//! | `mcp2518fd` | Microchip MCP2518FD CAN FD controller (an SPI device): instructions with CRC, registers, message RAM, FIFOs, TEF, filters, time base | Asimov 1 motion control board (RK3588) |
//! | `spi` | the device side of an SPI bus (`SpiDevice`) and a MOSI-to-MISO `Loopback` | Rockchip SPI (RK3588) |
//! | `sdio` | an SDIO card: CMD5/52/53, CCCR, FBR, CIS; the functions behind a trait | any SD host controller |
//! | `xhci` | xHCI 1.0 host controller core with configurable root ports | Jetson Nano |
//! | `dma` | guest RAM as a bus-mastering device reaches it | `xhci`, Jetson Nano |
//! | `timebase` | 24 MHz architectural timer ticks against nanoseconds | Allwinner H3, Rockchip RK3288 |
//!
//! A board attaches an I²C chip to its controller's bus at the chip's address; the
//! controller model (an SoC's) drives START, bytes and STOP.

pub mod act8846;
pub mod awinic;
pub mod bcm43455;
pub mod bcm4350;
pub mod dma;
pub mod dwc3;
pub mod h264;
pub mod hci;
pub mod wq9201s;
pub mod dw_hdmi;
pub mod gic;
pub mod hym8563;
pub mod i2c;
pub mod ina3221;
pub mod lsm6dsv;
pub mod mcp2518fd;
pub mod pci;
pub mod pl330;
pub mod rk808;
pub mod rtl8168;
pub mod sdio;
pub mod spi;
pub mod syr82x;
pub mod st25r100;
pub mod tegra_i2c;
pub mod timebase;
pub mod uart;
pub mod usb_pc;
pub mod usb_pc_audio;
pub mod vl53l8cx;
pub mod xhci;

pub use gic::{Gic, NCPU, SPURIOUS};
pub use uart::Uart;

pub mod gicv3;
pub mod pl011;
