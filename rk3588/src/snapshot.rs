//! Snapshots of the whole machine: cores, devices, virtual time, what was written to the disks,
//! and the RAM pages that are not zero. Restored into a machine built with the same options, the
//! guest goes on as if nothing had happened; on one thread, interpreted, to the instruction.
//!
//! Not in a snapshot: the disk images (the same must be attached), compiled code, host sockets
//! behind NAT, and recorded audio not yet collected.
use crate::{CoreState, Machine, Soc};
use emu_core::snap::{self, Snap, SnapError, R, W};

/// Of the layout: raise it when what is saved changes (4: the I/O controller, GPIO banks and
/// SPI controllers; 5: when each CAN frame was sent; 6: I2C7; 7: the cores' SCMI clocks; 8: what
/// each core last read from the counter, and its floor; 9: the LSM6DSV's FIFO, SFLP and register
/// banks).
const VERSION: u32 = 9;

emu_core::snap_enum!(CoreState { Off, Run, Wfi, Wfe });

impl Default for CoreState {
    fn default() -> Self { CoreState::Off }
}

// The chip and UART2's bus wiring are the board's options, not state. The RK3566's UART2 (the
// Microduck's servo bus) is not in snapshots yet.
impl Snap for Soc {
    fn save(&self, w: &mut W) {
        let Self { ram, uart, chip: _, uart_bus: _, bus: _, bus_uart3: _, rk_regs: _, ext: _, usb_otg: _, duck_audio: _, duck_board: _, camera_feed: _, world_feeds: _, rtc_unix: _, duck_spi: _, duck_face: _, duck_camera: _, uart_bt: _, bt: _, sdmmc1: _, uart_remote: _, remote: _, mmc, gpu, gmac, net, wire: _, gic, display, xhci, pcie, usb, audio, i2c7, grf, ioc, gpio, spi, spi_cs_gpio: _, spi_irq_gpio: _, vop2, scmi, now, hdmi, hdptx, next_net_poll, dirty, unknown } = self;
        snap::save_ram(w, ram);
        uart.save(w);
        mmc.save(w);
        gpu.save(w);
        gmac.save(w);
        snap::save_fitted(w, net);
        gic.save(w);
        display.save(w);
        xhci.save(w);
        pcie.save(w);
        usb.save(w);
        audio.save(w);
        i2c7.save(w);
        grf.save(w);
        ioc.save(w);
        gpio.save(w);
        spi.save(w);
        vop2.save(w);
        scmi.save(w);
        now.save(w);
        hdmi.save(w);
        snap::save_each(w, hdptx);
        next_net_poll.save(w);
        dirty.save(w);
        unknown.save(w);
    }
    fn load(&mut self, r: &mut R) -> Result<(), SnapError> {
        let Self { ram, uart, chip: _, uart_bus: _, bus: _, bus_uart3: _, rk_regs: _, ext: _, usb_otg: _, duck_audio: _, duck_board: _, camera_feed: _, world_feeds: _, rtc_unix: _, duck_spi: _, duck_face: _, duck_camera: _, uart_bt: _, bt: _, sdmmc1: _, uart_remote: _, remote: _, mmc, gpu, gmac, net, wire: _, gic, display, xhci, pcie, usb, audio, i2c7, grf, ioc, gpio, spi, spi_cs_gpio: _, spi_irq_gpio: _, vop2, scmi, now, hdmi, hdptx, next_net_poll, dirty, unknown } = self;
        snap::load_ram(r, ram)?;
        uart.load(r)?;
        mmc.load(r)?;
        gpu.load(r)?;
        gmac.load(r)?;
        snap::load_fitted(r, net, "a network (--net)")?;
        gic.load(r)?;
        display.load(r)?;
        xhci.load(r)?;
        pcie.load(r)?;
        usb.load(r)?;
        audio.load(r)?;
        i2c7.load(r)?;
        grf.load(r)?;
        ioc.load(r)?;
        gpio.load(r)?;
        spi.load(r)?;
        vop2.load(r)?;
        scmi.load(r)?;
        now.load(r)?;
        hdmi.load(r)?;
        snap::load_each(r, hdptx, "HDPTX registers")?;
        next_net_poll.load(r)?;
        dirty.load(r)?;
        unknown.load(r)
    }
}

impl Machine {
    /// The machine as a snapshot file. An error when it has state that cannot be saved (a disk
    /// that writes through to its image).
    pub fn save(&self) -> Result<Vec<u8>, String> {
        if self.soc.ext.is_some() { return Err("snapshots don't hold an RK3566 extension board's devices".into()); }
        snap::check_disk(self.soc.mmc.card.disk.as_deref())?;
        // the board's id is the snapshot's board: an Orange Pi 5's does not restore into a CM5
        Ok(snap::pack(self.board.id(), VERSION, &self.state()))
    }

    /// The state in a snapshot, unpacked.
    pub fn state(&self) -> Vec<u8> {
        let Self {
            board: _, cpus, state, gpu_probe, dtb: _, soc, now, cur, next_check, round_end, horizon: _, multi: _,
            #[cfg(not(target_arch = "wasm32"))]
            mt: _,
            irqs, exceptions, breakpoints: _,
        } = self;
        let mut w = W::default();
        w.u32(cpus.len() as u32);
        // `gpu_probe` is in the device tree the guest was given: the same machine must have it
        gpu_probe.save(&mut w);
        now.save(&mut w);
        cur.save(&mut w);
        next_check.save(&mut w);
        round_end.save(&mut w);
        irqs.save(&mut w);
        exceptions.save(&mut w);
        snap::save_each(&mut w, state);
        for c in cpus { c.save_state(&mut w); }
        // the counter's reads (a core never reads behind another core's last read): restored,
        // the cores read the counter as they would have
        for c in cpus { w.u64(c.sys.counter_read_ns); w.u64(c.sys.counter_floor_ns); }
        soc.save(&mut w);
        w.0
    }

    /// Continue from a snapshot made by `save`. After an error the machine is in pieces.
    pub fn restore(&mut self, file: &[u8]) -> Result<(), String> {
        let disks = [
            self.soc.mmc.card.disk.as_ref().map_or(0, |d| d.sectors()),
            self.soc.pcie.nvme.as_ref().and_then(|n| n.disk.as_ref()).map_or(0, |d| d.sectors()),
            self.soc.usb.storage.as_ref().map_or(0, |s| s.disk.sectors()),
        ];
        let limit = snap::limit(self.soc.ram.len(), disks.iter().sum());
        self.load_state(&snap::unpack(self.board.id(), VERSION, limit, file).map_err(|e| e.0)?).map_err(|e| e.0)
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), SnapError> {
        let mut r = R::new(state);
        let n = r.u32()? as usize;
        if n != self.cpus.len() {
            return Err(SnapError(format!("the snapshot's machine has {n} cores, this one {} (--smp {n})", self.cpus.len())));
        }
        if r.bool()? != self.gpu_probe { return Err(SnapError("the snapshot's machine was started with another --gpu".into())); }
        // the core threads start anew, at the restored time
        #[cfg(not(target_arch = "wasm32"))]
        { self.mt = None; }
        self.now.load(&mut r)?;
        let mut cur = 0usize;
        cur.load(&mut r)?;
        if cur >= n { return Err(SnapError(format!("core {cur} of {n}"))); }
        self.switch_to(cur); // it has the shared JIT
        self.next_check.load(&mut r)?;
        self.round_end.load(&mut r)?;
        self.irqs.load(&mut r)?;
        self.exceptions.load(&mut r)?;
        snap::load_each(&mut r, &mut self.state, "cores")?;
        for c in self.cpus.iter_mut() { c.load_state(&mut r)?; }
        for c in self.cpus.iter_mut() { (c.sys.counter_read_ns, c.sys.counter_floor_ns) = (r.u64()?, r.u64()?); }
        self.soc.load(&mut r)?;
        if r.p != state.len() { return Err(SnapError(format!("{} bytes too many", state.len() - r.p))); }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); }
        Ok(())
    }
}
