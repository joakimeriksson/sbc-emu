//! Snapshot round trips of state the guest sets once and never sends again.

use crate::machine::Machine;
use crate::Model;

#[test]
fn snapshot_keeps_the_firmware_clocks_and_gpio_expander() {
    // what the vc4 driver set for 1080p: the pixel clock (firmware clock 9) at 148.5 MHz, the
    // HDMI state machine (13) for 48 kHz audio; and an expander line driven as an output
    let mut m = Machine::new(Model::B3, 256 << 20, 1);
    m.enable_kms(1920, 1080, Default::default());
    m.soc.mbox.rates[9] = 148_500_000;
    m.soc.mbox.rates[13] = 163_682_864;
    m.soc.mbox.exp_gpio_out = 0x41;
    let snap = m.save().unwrap();

    let mut r = Machine::new(Model::B3, 256 << 20, 1);
    r.enable_kms(1920, 1080, Default::default());
    r.restore(&snap).unwrap();
    assert_eq!((r.soc.mbox.rates[9], r.soc.mbox.rates[13]), (148_500_000, 163_682_864));
    assert_eq!(r.soc.mbox.exp_gpio_out, 0x41);
    // the pixel valve runs at the restored pixel clock, not the default 250 MHz
    r.soc.device_lines(r.now + 1);
    assert_eq!(r.soc.vc4.as_ref().unwrap().pixel_hz, 148_500_000);
    // the monitor is still plugged in: the 3B's hot-plug line (expander line 4, active low)
    assert_eq!(r.soc.mbox.exp_gpio_in & 1 << 4, 0);
}
