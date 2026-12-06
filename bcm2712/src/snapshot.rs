//! Snapshots of the whole machine: cores, devices, virtual time and the RAM pages that are not
//! zero. Restored into a machine built with the same options (`--smp`, `--ram-mb`), the guest
//! goes on as if nothing had happened; interpreted, to the instruction.
use crate::{CoreState, Machine, Soc};
use emu_core::snap::{self, Snap, SnapError, R, W};

/// Of the layout: raise it when what is saved changes. 2: the GIC's 320 lines, `pcie2`, the
/// RP1 and MIP0, the network. 3: each USB host's second USB 2.0 root port (and a USB stick
/// on it, `--usb-drive`).
const VERSION: u32 = 3;
/// The board a snapshot belongs to (its `--board` id).
pub const BOARD: &str = "pi5";

emu_core::snap_enum!(CoreState { Off, Run, Wfi, Wfe });

impl Default for CoreState {
    fn default() -> Self { CoreState::Off }
}

impl Snap for Soc {
    fn save(&self, w: &mut W) {
        let Self { ram, uart, gic, rng, pcie, mip, net, wire: _, next_net_poll, now, cur, dirty, unknown, hat: _ } = self;
        snap::save_ram(w, ram);
        uart.save_state(w);
        gic.save_state(w);
        rng.save_state(w);
        pcie.save_state(w);
        mip.save_state(w);
        snap::save_fitted(w, net);
        next_net_poll.save(w);
        now.save(w);
        cur.save(w);
        dirty.save(w);
        unknown.save(w);
    }
    fn load(&mut self, r: &mut R) -> Result<(), SnapError> {
        let Self { ram, uart, gic, rng, pcie, mip, net, wire: _, next_net_poll, now, cur, dirty, unknown, hat: _ } = self;
        snap::load_ram(r, ram)?;
        uart.load_state(r)?;
        gic.load_state(r)?;
        rng.load_state(r)?;
        pcie.load_state(r)?;
        mip.load_state(r)?;
        snap::load_fitted(r, net, "a network (--net)")?;
        next_net_poll.load(r)?;
        now.load(r)?;
        cur.load(r)?;
        dirty.load(r)?;
        unknown.load(r)
    }
}

impl Machine {
    /// The machine as a snapshot file.
    pub fn save(&self) -> Result<Vec<u8>, String> {
        // the PCM2900C (a USB sound card) and the HAT's watch are not in the snapshot format
        if self.soc.hat.is_some() { return Err("snapshots of the Asimov 1 head (asimov-head) are not implemented: its USB sound card is not in the snapshot format".into()); }
        Ok(snap::pack(BOARD, VERSION, &self.state()))
    }

    /// The state in a snapshot, unpacked.
    pub fn state(&self) -> Vec<u8> {
        let Self { cpus, state, dtb: _, soc, now, cur, next_check, round_end, horizon: _, irqs, exceptions, breakpoints: _ } = self;
        let mut w = W::default();
        w.u32(cpus.len() as u32);
        now.save(&mut w);
        cur.save(&mut w);
        next_check.save(&mut w);
        round_end.save(&mut w);
        irqs.save(&mut w);
        exceptions.save(&mut w);
        snap::save_each(&mut w, state);
        for c in cpus { c.save_state(&mut w); }
        soc.save(&mut w);
        w.0
    }

    /// Continue from a snapshot made by `save`. After an error the machine is in pieces.
    pub fn restore(&mut self, file: &[u8]) -> Result<(), String> {
        let limit = snap::limit(self.soc.ram.len(), 0);
        self.load_state(&snap::unpack(BOARD, VERSION, limit, file).map_err(|e| e.0)?).map_err(|e| e.0)
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), SnapError> {
        let mut r = R::new(state);
        let n = r.u32()? as usize;
        if n != self.cpus.len() {
            return Err(SnapError(format!("the snapshot's machine has {n} cores, this one {} (--smp {n})", self.cpus.len())));
        }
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
        // what the cores read from the counter before the snapshot is not in it
        arm_a64::sysreg::counter_reads_after_restore(&mut self.cpus, self.now);
        self.soc.load(&mut r)?;
        if r.p != state.len() { return Err(SnapError(format!("{} bytes too many", state.len() - r.p))); }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); }
        Ok(())
    }
}
