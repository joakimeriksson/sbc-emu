//! The GPU firmware's side of the interface the kernel driver talks to, played by the emulator
//! instead of running firmware on the GPU's MIPS core. Two drivers are served:
//!
//! - mainline Linux's `powervr` (`pvr_rogue_fwif.h`), with the emulator's own stand-in
//!   firmware file (`crate::firmware`);
//! - Imagination's closed DDK 1.19 driver (`pvrsrvkm`, StarFive's Linux), with the real
//!   firmware image (`rgx.fw.36.50.54.182`), which the driver loads into memory but which does
//!   not run here. Its interface is `rgx_fwif_km.h` and `rgx_fwif_shared.h` of DDK 1.19@6345021.
//!
//! Both drivers boot the firmware the same way: the boot data (`RGXMIPSFW_BOOT_DATA`, the
//! first bytes of the MIPS_BOOT_DATA section, which MIPS_ADDR_REMAP2 points at) names the
//! pages of the firmware's MIPS page table. Firmware addresses (0xC000_0000 + offset into the
//! firmware heap) go through it.
//!
//! The init structures are ordinary allocations in the firmware heap's config subheap, which
//! is the top 192 KiB of the heap (`rgx_heap_firmware.h`: `RGX_FIRMWARE_CONFIG_HEAP_BASE`),
//! one 64 KiB granule each (`RGX_FIRMWARE_CONFIG_HEAP_ALLOC_GRANULARITY`): the connection
//! control, the OS init and the system init structures. The heap is 16 MiB under mainline
//! and 32 MiB under StarFive's DDK build (`RGX_FW_HEAP_SHIFT 25`); its size follows from the
//! page table's size in the boot data. Which driver is talking is told by where its system
//! init structure has the trace partition marker (`ui32MarkerVal`, 1), which both set; the
//! other driver's marker offset is ordinary data, so when both read 1 the heap's size decides.
use emu_core::FlatRam;

const FW_BASE: u32 = 0xc000_0000;
/// The config subheap: three 64 KiB granules at the top of the firmware heap.
const CONFIG_GRANULE: u32 = 0x1_0000;
const CONFIG_HEAP_SIZE: u32 = 3 * CONFIG_GRANULE;
/// The firmware heap of StarFive's DDK build (`RGX_FW_HEAP_SHIFT 25`); mainline's is 16 MiB.
const DDK_HEAP_SIZE: u64 = 32 << 20;
/// `RGXMIPSFW_BOOT_DATA` (`rgx_mips.h`): page table pages, their log2 size and number.
const BOOT_DATA_PT_ADDR: u64 = 16;
const BOOT_DATA_PT_LOG2_PAGE_SIZE: u64 = 48;
const BOOT_DATA_PT_NUM_PAGES: u64 = 52;
/// `RGXMIPSFW_MAX_NUM_PAGETABLE_PAGES`
const MAX_PT_PAGES: u32 = 4;

// struct rogue_fwif_osinit, RGXFWIF_OSINIT: the same in both
const OSINIT_KCCB_CTL: u32 = 0;
const OSINIT_KCCB: u32 = 4;
const OSINIT_KCCB_RTN: u32 = 8;
const OSINIT_FW_OS_DATA: u32 = 36;
// struct rogue_fwif_osdata, RGXFWIF_OSDATA: aui32InterruptCount[RGXFW_THREAD_NUM = 1]
const OSDATA_INTERRUPT_COUNT: u32 = 560;
// struct rogue_fwif_sysdata, RGXFWIF_SYSDATA: ePowState
const SYSDATA_POW_STATE: u32 = 8;
// struct rogue_fwif_ccb_ctl, RGXFWIF_CCB_CTL
const CCB_WRITE_OFFSET: u32 = 0;
/// sizeof(struct rogue_fwif_kccb_cmd), sizeof(RGXFWIF_KCCB_CMD): mainline's slot size; DDK
/// 1.19 names its own in RGXFWIF_CCB_CTL.ui32CmdSize (88 in StarFive's build too)
const KCCB_CMD_SIZE: u32 = 88;
/// RGXFWIF_CCB_CTL.ui32CmdSize (DDK 1.19)
const DDK_CCB_CMD_SIZE: u32 = 12;
/// At most this many commands are taken from a ring at a time (guest-controlled offsets
/// must not hang the emulator).
const MAX_RING_STEPS: u32 = 4096;
/// The largest client command accepted (the biggest, a FRAG, is 480 bytes).
const MAX_CCB_CMD_SIZE: u32 = 64 * 1024;

/// RGXFWIF_POW_STATE / enum rogue_fwif_pow_state
const POW_OFF: u32 = 0;
const POW_FORCED_IDLE: u32 = 2;
const POW_IDLE: u32 = 3;
/// RGXFW_CONNECTION_FW_ACTIVE: the connection with the OS is established
const CONNECTION_FW_ACTIVE: u32 = 2;

pub const KCCB_CMD_KICK: u32 = 0x2abc_0065;
pub const KCCB_CMD_MMUCACHE: u32 = 0x2abc_0066;
pub const KCCB_CMD_CLEANUP: u32 = 0x2abc_006a;
pub const KCCB_CMD_POW: u32 = 0x2abc_006b;
pub const KCCB_CMD_HEALTH_CHECK: u32 = 0x2abc_0073;
pub const KCCB_CMD_COMBINED_GEOM_FRAG_KICK: u32 = 0x2abc_0075;
const RTN_EXECUTED: u32 = 1;

// struct rogue_fwif_fwcommoncontext, RGXFWIF_FWCOMMONCONTEXT: the same in both
const CTX_CCBCTL: u32 = 0;
const CTX_CCB: u32 = 4;
const CTX_MEM_CONTEXT: u32 = 136;
// struct rogue_fwif_cccb_ctl, RGXFWIF_CCCB_CTL: the same in both
const CCCB_WRITE_OFFSET: u32 = 0;
const CCCB_READ_OFFSET: u32 = 4;
const CCCB_WRAP_MASK: u32 = 12;

// job commands: 201.. with the magic and ROGUE_CCB_TYPE_TASK (bit 15)
/// RGX_CCB_TYPE_TASK: the command is a job for a data master
const CCB_TYPE_TASK: u32 = 1 << 15;
pub const CCB_CMD_GEOM: u32 = 0x2abc_80c9;
pub const CCB_CMD_FRAG: u32 = 0x2abc_80cb;
pub const CCB_CMD_FRAG_PR: u32 = 0x2abc_80cc;
pub const CCB_CMD_TQ_3D: u32 = 0x2abc_80ca;
pub const CCB_CMD_CDM: u32 = 0x2abc_80cd;
pub const CCB_CMD_FENCE: u32 = 0x2abc_00d4;
pub const CCB_CMD_UPDATE: u32 = 0x2abc_00d5;
pub const CCB_CMD_FENCE_PR: u32 = 0x2abc_00d7;
/// DDK 1.19's read-modify-write updates (RGXFWIF_CCB_CMD_TYPE_RMW_UPDATE, 214, and
/// UNFENCED_RMW_UPDATE, 219), which its TDM transfers queue: not modelled
const DDK_CCB_CMD_RMW_UPDATE: u32 = 0x2abc_00d6;
const DDK_CCB_CMD_UNFENCED_RMW_UPDATE: u32 = 0x2abc_00db;
/// RGXFWIF_CCB_CMD_TYPE_ABORT: a 3D command (CMDTA3D_SHARED first) that discards its HWRT
/// data's scene instead of rendering it
const DDK_CCB_CMD_ABORT: u32 = 0x2abc_80d3;
pub const CCB_CMD_UNFENCED_UPDATE: u32 = 0x2abc_00dc;

/// Where the two drivers' structures differ: offsets the firmware uses and command numbers.
struct Iface {
    /// the system init structure: its pointer to the system data, the flag the driver waits
    /// for, the trace partition marker the driver sets to 1
    sysinit_fw_sys_data: u32,
    sysinit_firmware_started: u32,
    sysinit_marker: u32,
    /// the OS data: executed kernel commands, the power-request sync primitive
    osdata_kccb_cmds_executed: u32,
    osdata_power_sync: u32,
    /// a command ring's control block: read offset, wrap mask
    ccb_read_offset: u32,
    ccb_wrap_mask: u32,
    /// kernel command numbers (KICK and MMUCACHE are the same in both)
    kccb_pow: u32,
    kccb_combined_kick: u32,
    /// a client command's header
    cmd_header_size: u32,
    /// the client UNFENCED_UPDATE command (the others are the same in both)
    ccb_unfenced_update: u32,
}

/// Mainline's `pvr_rogue_fwif.h`.
const MAINLINE: Iface = Iface {
    sysinit_fw_sys_data: 324,
    sysinit_firmware_started: 352,
    sysinit_marker: 356,
    osdata_kccb_cmds_executed: 568,
    osdata_power_sync: 572,
    ccb_read_offset: 128,
    ccb_wrap_mask: 132,
    kccb_pow: KCCB_CMD_POW,
    kccb_combined_kick: KCCB_CMD_COMBINED_GEOM_FRAG_KICK,
    cmd_header_size: 40,
    ccb_unfenced_update: CCB_CMD_UNFENCED_UPDATE,
};

/// DDK 1.19's `rgx_fwif_km.h`, as StarFive builds it (`config_kernel.h`: one OS, no
/// workload estimation, `PVRSRV_STALLED_CCB_ACTION`): RGXFWIF_SYSINIT (sFwSysData,
/// bFirmwareStarted, ui32MarkerVal), RGXFWIF_OSDATA (ui32KCCBCmdsExecuted, sPowerSync),
/// RGXFWIF_CCB_CTL (16 bytes, not cache-line split like mainline's), RGXFWIF_KCCB_CMD_TYPE,
/// RGXFWIF_CCB_CMD_HEADER (16 bytes), RGXFWIF_CCB_CMD_TYPE.
const DDK119: Iface = Iface {
    sysinit_fw_sys_data: 884,
    sysinit_firmware_started: 912,
    sysinit_marker: 916,
    osdata_kccb_cmds_executed: 564,
    osdata_power_sync: 568,
    ccb_read_offset: 4,
    ccb_wrap_mask: 8,
    kccb_pow: ddk::KCCB_CMD_POW,
    kccb_combined_kick: ddk::KCCB_CMD_COMBINED_TA_3D_KICK,
    cmd_header_size: 16,
    ccb_unfenced_update: ddk::CCB_CMD_UNFENCED_UPDATE,
};

/// DDK 1.19 (`rgx_fwif_km.h`, `pvrversion.h`, `rgx_options.h`, `rgx_mips.h`).
pub mod ddk {
    /// RGXFWIF_KCCB_CMD_POW (200), RGXFWIF_KCCB_CMD_COMBINED_TA_3D_KICK (113)
    pub const KCCB_CMD_POW: u32 = 0x2abc_00c8;
    pub const KCCB_CMD_COMBINED_TA_3D_KICK: u32 = 0x2abc_0071;
    /// RGXFWIF_HWRTDATA.sHWRTDataCommonFwAddr
    pub const HWRTDATA_COMMON: u32 = 68;
    /// RGXFWIF_CCB_CMD_TYPE_UNFENCED_UPDATE
    pub const CCB_CMD_UNFENCED_UPDATE: u32 = 0x2abc_00da;
    /// RGXFWIF_OSINIT.sRGXCompChecks: RGXFWIF_COMPCHECKS
    pub const OSINIT_COMP_CHECKS: u32 = 40;
    pub const COMP_HW_BVNC: u32 = 0;
    pub const COMP_FW_BVNC: u32 = 16;
    pub const COMP_FW_PROCESSOR_VERSION: u32 = 32;
    pub const COMP_DDK_VERSION: u32 = 36;
    pub const COMP_DDK_BUILD: u32 = 40;
    pub const COMP_BUILD_OPTIONS: u32 = 44;
    pub const COMP_INIT_OPTIONS: u32 = 48;
    pub const COMP_UPDATED: u32 = 56;
    /// RGXFWIF_COMPCHECKS_BVNC: ui32LayoutVersion, then ui64BVNC at 8
    pub const COMPCHECKS_LAYOUT_VERSION: u32 = 3;
    /// RGXMIPSFW_CORE_ID_VALUE
    pub const MIPS_CORE_ID: u32 = 1;
    /// PVRVERSION_PACK(1, 19) and PVRVERSION_BUILD of DDK 1.19@6345021, the version of the
    /// firmware image StarFive ships (`rgx.fw.36.50.54.182`)
    pub const DDK_VERSION: u32 = 1 << 16 | 19;
    pub const DDK_BUILD: u32 = 6_345_021;
    /// the firmware's build options: OPTIONS_RGX_EN (a release build on hardware)
    pub const BUILD_OPTIONS: u32 = 0x10;
    /// RGXFWIF_SYSDATA: asOsRuntimeFlagsMirror[0] and ui32HWRStateFlags
    pub const SYSDATA_OS_RUNTIME_FLAGS: u32 = 44;
    pub const SYSDATA_HWR_STATE_FLAGS: u32 = 3560;
    /// RGXFWIF_OS_RUNTIME_FLAGS: bfOsState ACTIVE (2), bfFLOk
    pub const OS_RUNTIME_ACTIVE: u32 = 2 | 1 << 3;
    /// RGXFWIF_HWR_HARDWARE_OK
    pub const HWR_HARDWARE_OK: u32 = 1;
    /// RGXFWIF_SYSINIT.sAlignChecks: the alignment-check array (`rgx_fwif_alignchecks.h`).
    /// The driver writes its own part (a count, then RGXFW_ALIGN_CHECKS_INIT_KM); the firmware
    /// adds the client's part after it (a count, then RGXFW_ALIGN_CHECKS_INIT), which the
    /// driver compares with the user-mode driver's when a process connects.
    pub const SYSINIT_ALIGN_CHECKS: u32 = 900;
    /// The length of the driver's part (RGXFW_ALIGN_CHECKS_INIT_KM: 25 entries). The driver
    /// allocates room for its part and RGXFW_ALIGN_CHECKS_UM_MAX (128) client entries; a
    /// driver part of another length is not this driver's, and the client part is not written.
    pub const ALIGN_CHECKS_KM: u32 = 25;
    /// RGXFW_ALIGN_CHECKS_INIT as DDK 1.19's firmware for 36.50.54.182 has it (no TLA, no
    /// FASTRENDER_DM): sizes and member offsets of the structures the firmware shares with
    /// the user-mode driver. Read from `rgx.fw.36.50.54.182`; all but the four client
    /// commands' (RGXFWIF_CMDTA, CMD3D, CMDTRANSFER, CMD_COMPUTE, whose header is not in the
    /// kernel tree) are also what `rgx_fwif_km.h` and `rgx_fwif_hwperf.h` give.
    pub const ALIGN_CHECKS_UM: [u32; 43] = [
        448, 0, 8, 440, 444, // RGXFWIF_TRACEBUF: size, ui32LogType, sTraceBuf, ui32TraceBufSizeInDWords, ui32TracebufFlags
        3608, 8, 28, 40, 3536, 3560, // RGXFWIF_SYSDATA: size, ePowState, ui32HWPerfDropCount, ui32LastDropOrdinal, ui32FWFaults, ui32HWRStateFlags
        576, 8, 564, // RGXFWIF_OSDATA: size, ui32HostSyncCheckMark, ui32KCCBCmdsExecuted
        2336, 2192, 2228, 2264, 2300, // RGXFWIF_HWRINFOBUF: size, aui32HwrDm{LockedUp,Overran,Recovered,FalseDetect}Count
        64, 16, // RGXFWIF_CMDTA: size, sGeomRegs
        320, 16, // RGXFWIF_CMD3D: size, s3DRegs
        160, 8, // RGXFWIF_CMDTRANSFER: size, sTransRegs
        48, 8, // RGXFWIF_CMD_COMPUTE: size, sCDMRegs
        64, 0, 20, 28, // RGXFWIF_FREELIST: size, psFreeListDevVAddr, ui32MaxPages, ui32CurrentPages
        256, 104, 0, 80, 8, 76, // RGXFWIF_HWRTDATA: size, psVHeapTableDevVAddr, psPMMListDevVAddr, apsFreeLists, ui64VCECatBase, eState
        88, 0, // RGXFWIF_HWRTDATA_COMMON: size, bTACachesNeedZeroing
        64, 16, // RGXFWIF_HWPERF_CTL_BLK: size, aui64CounterCfg
        4096, 8, // RGXFWIF_HWPERF_CTL: size, SelCntr
    ];
    /// RGXFWIF_POWER_TYPE and RGXFWIF_POWER_FORCE_IDLE_TYPE (RGXFWIF_POWER_REQUEST); mainline's
    /// `rogue_fwif_power_type` and `rogue_fwif_power_force_idle_type` are the same
    pub const POW_OFF_REQ: u32 = 1;
    pub const POW_FORCED_IDLE_REQ: u32 = 2;
    pub const POWER_FORCE_IDLE: u32 = 1;
}

#[derive(Default)]
pub struct Firmware {
    /// running (between the driver releasing the MIPS core and a power-off or reset)
    pub running: bool,
    /// the driver talking is Imagination's DDK 1.19 (`pvrsrvkm`), not mainline's `powervr`
    pub ddk: bool,
    /// serve DDK 1.19's driver (SBC_GPU_DDK=1). Off by default: of its jobs only what a simple
    /// GLES program submits is run (`gfx`, `ddk`), so a desktop that takes the GPU through it
    /// may draw wrongly or not at all; unserved, the driver gives up at boot and the desktop
    /// draws in software, as without this support.
    pub serve_ddk: bool,
    /// the "not served" message was printed
    told_unserved: bool,
    /// physical address of the boot data (`struct rogue_mipsfw_boot_data`, RGXMIPSFW_BOOT_DATA)
    boot_data: u64,
    /// the MIPS page table's geometry, from the boot data: log2 of its page size, its pages
    pt_log2_page_size: u32,
    pt_pages: u32,
    /// the config subheap (connection control, OS init, system init)
    config: u32,
    kccb_ctl: u32,
    kccb: u32,
    kccb_rtn: u32,
    osdata: u32,
    sysdata: u32,
    /// an interrupt to the host is due
    irq: bool,
    /// statistics
    pub boots: u64,
    pub commands: u64,
    pub jobs: u64,
    /// compute invocations run, and GPU programs abandoned on an unimplemented instruction
    pub invocations: u64,
    pub gpu_faults: u64,
    /// DDK 1.19 commands skipped (not modelled): compute jobs, read-modify-write updates and
    /// task commands other than geometry, fragment, partial render, TQ_3D and abort
    pub unrun_jobs: u64,
    /// the 3D pipeline: scenes between their geometry and fragment jobs
    pub gfx: crate::gfx::Gfx,
    pub trace: bool,
    /// trace only the first this many GPU jobs (SBC_GPU_TRACE_JOBS; 0 = all)
    pub trace_jobs: u64,
}

impl Firmware {
    fn iface(&self) -> &'static Iface {
        if self.ddk {
            &DDK119
        } else {
            &MAINLINE
        }
    }

    /// The page table's geometry as the boot data gives it: a page size the MIPS can map
    /// (4, 16 or 64 KiB) and one to four pages; anything else is taken as mainline's four
    /// 4 KiB pages.
    fn pt_geometry(ram: &FlatRam, boot_data: u64) -> (u32, u32) {
        let log2 = read32(ram, boot_data.wrapping_add(BOOT_DATA_PT_LOG2_PAGE_SIZE)).unwrap_or(0);
        let pages = read32(ram, boot_data.wrapping_add(BOOT_DATA_PT_NUM_PAGES)).unwrap_or(0);
        if matches!(log2, 12 | 14 | 16) && (1..=MAX_PT_PAGES).contains(&pages) {
            (log2, pages)
        } else {
            (12, MAX_PT_PAGES)
        }
    }

    /// A firmware address to a physical one, through the driver's MIPS page table: 32-bit
    /// entries, one per 4 KiB page of the heap, over the pages named in the boot data; an
    /// entry is valid with bit 1 set and holds the page frame in bits 29:6
    /// (RGXMIPSFW_ENTRYLO_PFN_MASK_ABOVE_32BIT).
    fn translate(&self, ram: &FlatRam, fw_addr: u32) -> Option<u64> {
        let (log2, pages) = if self.pt_pages == 0 { (12, MAX_PT_PAGES) } else { (self.pt_log2_page_size, self.pt_pages) };
        let entry = (fw_addr.checked_sub(FW_BASE)? as u64 >> 12) * 4;
        let page = entry >> log2;
        if page >= pages as u64 {
            return None;
        }
        let pt_page = read64(ram, self.boot_data.wrapping_add(BOOT_DATA_PT_ADDR + 8 * page))?;
        let pte = read32(ram, (pt_page & 0xff_ffff_f000).wrapping_add(entry & ((1 << log2) - 1)))?;
        if pte & 2 == 0 {
            return None;
        }
        Some((((pte as u64) & 0x3fff_ffc0) >> 6) << 12 | (fw_addr & 0xfff) as u64)
    }

    fn rd(&self, ram: &FlatRam, fw_addr: u32) -> u32 {
        self.translate(ram, fw_addr).and_then(|pa| read32(ram, pa)).unwrap_or(0)
    }

    fn wr(&self, ram: &mut FlatRam, fw_addr: u32, v: u32) {
        if let Some(pa) = self.translate(ram, fw_addr) {
            let _ = ram.load(pa, &v.to_le_bytes());
        } else if self.trace {
            eprintln!("[gpu fw] write to unmapped firmware address {fw_addr:#x}");
        }
    }

    /// The driver released the MIPS core: find the init structures, report the firmware
    /// started and idle, and serve anything already queued.
    pub fn boot(&mut self, ram: &mut FlatRam, boot_data: u64) {
        self.boot_data = boot_data;
        (self.pt_log2_page_size, self.pt_pages) = Self::pt_geometry(ram, boot_data);
        // the heap the page table covers, and its config subheap at the top
        let heap = ((self.pt_pages as u64) << self.pt_log2_page_size) / 4 * 4096;
        self.config = FW_BASE.wrapping_add(heap as u32).wrapping_sub(CONFIG_HEAP_SIZE);
        let sysinit = self.config + 2 * CONFIG_GRANULE;
        let marker = |fw: &Self, iface: &Iface| fw.rd(ram, sysinit + iface.sysinit_marker) == 1;
        let (mainline, ddk) = (marker(self, &MAINLINE), marker(self, &DDK119));
        if !mainline && !ddk {
            if self.trace {
                eprintln!("[gpu fw] boot: no sysinit at {sysinit:#x} (boot data {boot_data:#x})");
            }
            return;
        }
        let ddk = ddk && (!mainline || heap == DDK_HEAP_SIZE);
        // a firmware that has served DDK 1.19 keeps serving it (restored from a snapshot taken
        // with SBC_GPU_DDK=1 into a run without it, its driver is already up)
        if ddk && !self.serve_ddk && !(self.ddk && self.boots > 0) {
            if !self.told_unserved {
                eprintln!("[gpu fw] Imagination's DDK 1.19 driver: not served (only some of its GPU jobs are modelled; SBC_GPU_DDK=1 serves it)");
                self.told_unserved = true;
            }
            return;
        }
        self.ddk = ddk;
        let osinit = self.config + CONFIG_GRANULE;
        let iface = self.iface();
        self.kccb_ctl = self.rd(ram, osinit + OSINIT_KCCB_CTL);
        self.kccb = self.rd(ram, osinit + OSINIT_KCCB);
        self.kccb_rtn = self.rd(ram, osinit + OSINIT_KCCB_RTN);
        self.osdata = self.rd(ram, osinit + OSINIT_FW_OS_DATA);
        self.sysdata = self.rd(ram, sysinit + iface.sysinit_fw_sys_data);
        if self.ddk {
            self.ddk_boot(ram, osinit, sysinit);
        }
        // the connection is active (RGXFWIF_CONNECTION_CTL.eConnectionFwState)
        self.wr(ram, self.config, CONNECTION_FW_ACTIVE);
        self.wr(ram, self.sysdata.wrapping_add(SYSDATA_POW_STATE), POW_IDLE);
        self.running = true;
        self.boots = self.boots.wrapping_add(1);
        // firmware_started last: it is what the driver waits for
        self.wr(ram, sysinit + iface.sysinit_firmware_started, 1);
        if self.trace {
            let who = if self.ddk { "DDK 1.19" } else { "mainline" };
            eprintln!("[gpu fw] booted for {who}: config {:#x} kccb ctl {:#x} cmds {:#x} rtn {:#x}", self.config, self.kccb_ctl, self.kccb, self.kccb_rtn);
        }
        self.doorbell(ram);
    }

    /// What DDK 1.19's firmware reports at boot: its part of the alignment checks, the
    /// compatibility data the driver checks (`RGXDevInitCompatCheck`: build options, DDK
    /// version and build, firmware and hardware BVNC, the MIPS core's ID;
    /// RGXFWIF_OSINIT.sRGXCompChecks, set last by `bUpdated`), and the OS's runtime state and
    /// the hardware state in the system data.
    fn ddk_boot(&mut self, ram: &mut FlatRam, osinit: u32, sysinit: u32) {
        use ddk::*;
        // the client's part of the alignment checks, after the driver's (whose length the
        // driver wrote; a larger one than the driver can have is not followed)
        let align = self.rd(ram, sysinit + SYSINIT_ALIGN_CHECKS);
        let km = self.rd(ram, align);
        if align != 0 && km == ALIGN_CHECKS_KM {
            let um = align.wrapping_add(4 * (1 + km));
            self.wr(ram, um, ALIGN_CHECKS_UM.len() as u32);
            for (i, &v) in ALIGN_CHECKS_UM.iter().enumerate() {
                self.wr(ram, um.wrapping_add(4 * (1 + i as u32)), v);
            }
        }
        let c = osinit + OSINIT_COMP_CHECKS;
        let bvnc = crate::firmware::PACKED_BVNC;
        for at in [c + COMP_HW_BVNC, c + COMP_FW_BVNC] {
            self.wr(ram, at, COMPCHECKS_LAYOUT_VERSION);
            self.wr(ram, at + 8, bvnc as u32);
            self.wr(ram, at + 12, (bvnc >> 32) as u32);
        }
        self.wr(ram, c + COMP_FW_PROCESSOR_VERSION, MIPS_CORE_ID);
        self.wr(ram, c + COMP_DDK_VERSION, DDK_VERSION);
        self.wr(ram, c + COMP_DDK_BUILD, DDK_BUILD);
        self.wr(ram, c + COMP_BUILD_OPTIONS, BUILD_OPTIONS);
        // sInitOptions.ui8OsCountSupport: one OS
        self.wr(ram, c + COMP_INIT_OPTIONS, 1);
        self.wr(ram, c + COMP_UPDATED, 1);
        self.wr(ram, self.sysdata.wrapping_add(SYSDATA_OS_RUNTIME_FLAGS), OS_RUNTIME_ACTIVE);
        self.wr(ram, self.sysdata.wrapping_add(SYSDATA_HWR_STATE_FLAGS), HWR_HARDWARE_OK);
    }

    pub fn halt(&mut self) {
        self.running = false;
    }

    /// The host rang the kernel command ring: execute everything queued.
    ///
    /// Everything here comes from guest memory, so the walk is bounded: at most one ring's
    /// worth of commands (`MAX_RING_STEPS`), offsets masked to the ring, and it stops if
    /// the read offset would not move (a zero wrap mask).
    pub fn doorbell(&mut self, ram: &mut FlatRam) {
        if !self.running {
            return;
        }
        let iface = self.iface();
        let mut any = false;
        for _ in 0..MAX_RING_STEPS {
            let (wr, rd) = (self.rd(ram, self.kccb_ctl.wrapping_add(CCB_WRITE_OFFSET)), self.rd(ram, self.kccb_ctl.wrapping_add(iface.ccb_read_offset)));
            if wr == rd || !self.running {
                break;
            }
            let wrap = self.rd(ram, self.kccb_ctl.wrapping_add(iface.ccb_wrap_mask));
            let rd = rd & wrap;
            let next = rd.wrapping_add(1) & wrap;
            let cmd = self.kccb.wrapping_add(rd.wrapping_mul(self.kccb_cmd_size(ram)));
            let rtn = self.command(ram, cmd);
            self.wr(ram, self.kccb_rtn.wrapping_add(rd.wrapping_mul(4)), rtn);
            self.wr(ram, self.kccb_ctl.wrapping_add(iface.ccb_read_offset), next);
            let n = self.rd(ram, self.osdata.wrapping_add(iface.osdata_kccb_cmds_executed));
            self.wr(ram, self.osdata.wrapping_add(iface.osdata_kccb_cmds_executed), n.wrapping_add(1));
            self.commands = self.commands.wrapping_add(1);
            any = true;
            if next == rd {
                self.ring_fault("kernel command ring with a zero wrap mask");
                break;
            }
        }
        if any {
            let n = self.rd(ram, self.osdata.wrapping_add(OSDATA_INTERRUPT_COUNT));
            self.wr(ram, self.osdata.wrapping_add(OSDATA_INTERRUPT_COUNT), n.wrapping_add(1));
            self.irq = true;
        }
    }

    /// The kernel ring's slot size: DDK 1.19 names it in the ring's control block (a size
    /// that is not a whole number of words, or beyond 1 KiB, is not followed).
    fn kccb_cmd_size(&self, ram: &FlatRam) -> u32 {
        if !self.ddk {
            return KCCB_CMD_SIZE;
        }
        match self.rd(ram, self.kccb_ctl.wrapping_add(DDK_CCB_CMD_SIZE)) {
            n if n >= 8 && n <= 1024 && n % 4 == 0 => n,
            _ => KCCB_CMD_SIZE,
        }
    }

    /// A malformed command ring: counted as a GPU fault, reported once.
    fn ring_fault(&mut self, msg: &str) {
        if self.trace || self.gpu_faults == 0 {
            eprintln!("[gpu fw] {msg}");
        }
        self.gpu_faults = self.gpu_faults.wrapping_add(1);
    }

    /// One kernel command; returns its return-slot flags.
    fn command(&mut self, ram: &mut FlatRam, cmd: u32) -> u32 {
        let at = |off: u32| cmd.wrapping_add(off);
        let iface = self.iface();
        let ty = self.rd(ram, cmd);
        if self.trace {
            eprintln!("[gpu fw] kccb command {ty:#x}");
        }
        match ty {
            _ if ty == iface.kccb_pow => {
                let state = self.power_request(ram, cmd);
                if let Some(state) = state {
                    self.wr(ram, self.sysdata.wrapping_add(SYSDATA_POW_STATE), state);
                }
                let sync = self.rd(ram, self.osdata.wrapping_add(iface.osdata_power_sync));
                self.wr(ram, sync, 1);
                if state == Some(POW_OFF) {
                    self.running = false;
                }
            }
            KCCB_CMD_KICK => self.kick(ram, at(8)),
            _ if ty == iface.kccb_combined_kick => {
                self.kick(ram, at(8));
                // the second kick follows the first: 32 bytes under mainline, 28 under DDK 1.19
                // (RGXFWIF_KCCB_CMD_COMBINED_TA_3D_KICK_DATA.s3DCmdKickData)
                self.kick(ram, at(if self.ddk { 36 } else { 40 }));
            }
            KCCB_CMD_MMUCACHE => {
                // nothing is cached: translations are read from memory each time
                let (sync, value) = (self.rd(ram, at(12)), self.rd(ram, at(16)));
                if sync != 0 {
                    self.wr(ram, sync, value);
                }
            }
            // health check, cleanup (never busy), log type, free-list replies, HWPerf
            // configuration: acknowledged
            _ => {}
        }
        RTN_EXECUTED
    }

    /// The power state a power request leaves the firmware in, or None for one that keeps
    /// it. Both drivers (RGXFWIF_POWER_REQUEST, `struct rogue_fwif_power_request`): power
    /// off, a forced-idle request (forcing idle, or cancelling it), and changes of the powered
    /// units or the APM latency, which keep the state.
    fn power_request(&self, ram: &FlatRam, cmd: u32) -> Option<u32> {
        let kind = self.rd(ram, cmd.wrapping_add(8));
        match kind {
            ddk::POW_OFF_REQ => Some(POW_OFF),
            ddk::POW_FORCED_IDLE_REQ => Some(if self.rd(ram, cmd.wrapping_add(12)) == ddk::POWER_FORCE_IDLE { POW_FORCED_IDLE } else { POW_IDLE }),
            _ => None,
        }
    }

    /// A context's client command ring has new commands (`struct rogue_fwif_kccb_cmd_kick_data`,
    /// RGXFWIF_KCCB_CMD_KICK_DATA, at `kick`): run them in order.
    ///
    /// Under DDK 1.19 the geometry, fragment and transfer jobs run from their own layouts
    /// (`gfx::ddk`), and an abort drops its HWRT data's scene; its compute jobs,
    /// read-modify-write updates and other task commands (2D and TDM transfers, null and
    /// timestamp commands, ...) are not modelled: they are counted in `unrun_jobs` and skipped.
    ///
    /// The walk is bounded (`MAX_RING_STEPS`); a command whose size is not a multiple of 4,
    /// larger than `MAX_CCB_CMD_SIZE` or larger than the ring, or one that would not move
    /// the read offset, ends it (the ring is consumed up to the write offset) with a GPU
    /// fault.
    fn kick(&mut self, ram: &mut FlatRam, kick: u32) {
        let ctx = self.rd(ram, kick);
        let (ctl, ccb, mem_ctx) = (
            self.rd(ram, ctx.wrapping_add(CTX_CCBCTL)),
            self.rd(ram, ctx.wrapping_add(CTX_CCB)),
            self.rd(ram, ctx.wrapping_add(CTX_MEM_CONTEXT)),
        );
        // the page catalogue of the context's GPU virtual address space
        let pc = self.translate(ram, mem_ctx).and_then(|pa| read64(ram, pa)).unwrap_or(0);
        // the kick carries the new write offset and wrap mask; the firmware keeps them in the
        // control block
        let (woff, wrap) = (self.rd(ram, kick.wrapping_add(4)), self.rd(ram, kick.wrapping_add(8)));
        self.wr(ram, ctl.wrapping_add(CCCB_WRITE_OFFSET), woff);
        self.wr(ram, ctl.wrapping_add(CCCB_WRAP_MASK), wrap);
        let mut roff = self.rd(ram, ctl.wrapping_add(CCCB_READ_OFFSET)) & wrap;
        let woff = woff & wrap;
        let header = self.iface().cmd_header_size;
        let unfenced_update = self.iface().ccb_unfenced_update;
        let mut steps = 0;
        while roff != woff {
            steps += 1;
            if steps > MAX_RING_STEPS {
                self.ring_fault("client command ring: too many commands in one kick");
                roff = woff;
                break;
            }
            let hdr = ccb.wrapping_add(roff);
            let (ty, size) = (self.rd(ram, hdr), self.rd(ram, hdr.wrapping_add(4)));
            let body = hdr.wrapping_add(header);
            if self.trace {
                eprintln!("[gpu fw] ctx {ctx:#x} ccb cmd {ty:#x} size {size}");
            }
            if size % 4 != 0 || size > MAX_CCB_CMD_SIZE || size as u64 + header as u64 > wrap as u64 + 1 {
                self.ring_fault(&format!("client command {ty:#x} with a bad size {size}"));
                roff = woff;
                break;
            }
            match ty {
                // all earlier work is complete when a command is reached: fences are met
                CCB_CMD_FENCE | CCB_CMD_FENCE_PR if self.ddk => self.ddk_ufos(ram, body, size, false),
                CCB_CMD_FENCE | CCB_CMD_FENCE_PR => {}
                _ if self.ddk && (ty == CCB_CMD_UPDATE || ty == unfenced_update) => self.ddk_ufos(ram, body, size, true),
                _ if ty == CCB_CMD_UPDATE || ty == unfenced_update => {
                    for i in 0..size / 8 {
                        let (addr, value) = (self.rd(ram, body.wrapping_add(8 * i)), self.rd(ram, body.wrapping_add(8 * i + 4)));
                        self.wr(ram, addr, value);
                    }
                }
                // a scene the DDK discards: its geometry must not join the next render
                DDK_CCB_CMD_ABORT if self.ddk && size >= 8 => {
                    let hwrt = self.rd(ram, body.wrapping_add(4));
                    self.gfx.abort(hwrt);
                }
                // DDK 1.19's compute jobs, read-modify-write updates (its TDM transfers') and
                // other task commands: not modelled
                _ if self.ddk && (ty == CCB_CMD_CDM || ty == DDK_CCB_CMD_RMW_UPDATE || ty == DDK_CCB_CMD_UNFENCED_RMW_UPDATE || (ty & CCB_TYPE_TASK != 0 && !matches!(ty, CCB_CMD_GEOM | CCB_CMD_FRAG | CCB_CMD_FRAG_PR | CCB_CMD_TQ_3D))) => {
                    if self.unrun_jobs == 0 {
                        eprintln!("[gpu fw] DDK 1.19 command {ty:#x}: not run (its compute jobs, RMW updates and task commands other than geometry, fragment and TQ_3D are not modelled)");
                    }
                    self.unrun_jobs = self.unrun_jobs.wrapping_add(1);
                }
                CCB_CMD_CDM => {
                    let mut vm = crate::vm::Vm::new(pc);
                    let trace = self.trace;
                    self.trace = self.job_trace();
                    crate::cdm::run(self, ram, &mut vm, body);
                    self.trace = trace;
                    self.jobs = self.jobs.wrapping_add(1);
                }
                // a partial render: only needed when the parameter buffer runs out, which it
                // never does here; its fences and updates are the commands around it
                CCB_CMD_FRAG_PR => {
                    self.jobs = self.jobs.wrapping_add(1);
                }
                CCB_CMD_GEOM | CCB_CMD_FRAG | CCB_CMD_TQ_3D => {
                    if self.ddk && self.trace {
                        self.ddk_dump(ram, ctx, pc, ty, body, size);
                    }
                    let words: Vec<u32> = (0..size / 4).map(|i| self.rd(ram, body.wrapping_add(4 * i))).collect();
                    // the render size: the HWRT data's common part (RGXFWIF_HWRTDATA_COMMON at
                    // HWRTDATA +68 under DDK 1.19), screen_pixel_max
                    let screen = match (ty, words.get(1)) {
                        (CCB_CMD_FRAG, Some(&hwrt)) => {
                            let common = self.rd(ram, hwrt.wrapping_add(if self.ddk { ddk::HWRTDATA_COMMON } else { 164 }));
                            self.rd(ram, common.wrapping_add(4))
                        }
                        _ => 0,
                    };
                    let mut vm = crate::vm::Vm::new(pc);
                    let mut mem = crate::cdm::GpuMem { ram, vm: &mut vm };
                    let trace = self.job_trace();
                    let r = match (ty, self.ddk) {
                        (CCB_CMD_GEOM, false) => self.gfx.geom(&mut mem, &words, trace),
                        (CCB_CMD_FRAG, false) => self.gfx.frag(&mut mem, &words, screen, trace),
                        (_, false) => self.gfx.transfer(&mut mem, &words, trace),
                        (CCB_CMD_GEOM, true) => self.gfx.geom_ddk(&mut mem, &words, trace),
                        (CCB_CMD_FRAG, true) => self.gfx.frag_ddk(&mut mem, &words, screen, trace),
                        (_, true) => self.gfx.transfer_ddk(&mut mem, &words, trace),
                    };
                    if let Err(e) = r {
                        if trace || self.gpu_faults == 0 {
                            eprintln!("[gpu gfx] job {ty:#x}: {e}");
                        }
                        self.gpu_faults = self.gpu_faults.wrapping_add(1);
                    }
                    self.jobs = self.jobs.wrapping_add(1);
                }
                _ => {}
            }
            let next = roff.wrapping_add(header).wrapping_add(size) & wrap;
            if next == roff {
                self.ring_fault("client command ring does not advance");
                roff = woff;
                break;
            }
            roff = next;
        }
        self.wr(ram, ctl.wrapping_add(CCCB_READ_OFFSET), roff);
        self.irq = true;
    }

    /// Trace: a DDK 1.19 job command, its HWRT data and context, and what SBC_GPU_DUMP names
    /// (`va:words` in hex:decimal, comma-separated; a `p` or `u` after the count
    /// disassembles PDS or USC code there).
    fn ddk_dump(&self, ram: &FlatRam, ctx: u32, pc: u64, ty: u32, body: u32, size: u32) {
        let words: Vec<u32> = (0..size / 4).map(|i| self.rd(ram, body.wrapping_add(4 * i))).collect();
        dump_words(&format!("ddk cmd {ty:#x} body"), &words);
        if ty == CCB_CMD_GEOM || ty == CCB_CMD_FRAG {
            let hwrt = words.get(1).copied().unwrap_or(0);
            let w: Vec<u32> = (0..64).map(|i| self.rd(ram, hwrt.wrapping_add(4 * i))).collect();
            dump_words(&format!("hwrt {hwrt:#x}"), &w);
            let common = w[ddk::HWRTDATA_COMMON as usize / 4];
            let w: Vec<u32> = (0..22).map(|i| self.rd(ram, common.wrapping_add(4 * i))).collect();
            dump_words(&format!("hwrt common {common:#x}"), &w);
        }
        let w: Vec<u32> = (0..48).map(|i| self.rd(ram, ctx.wrapping_add(4 * i))).collect();
        dump_words(&format!("ctx {ctx:#x}"), &w);
        let mut vm = crate::vm::Vm::new(pc);
        let dump_va = |vm: &mut crate::vm::Vm, ram: &FlatRam, label: &str, va: u64, n: u64| {
            let w: Vec<u32> = (0..n).map(|i| vm.read32(ram, va.wrapping_add(4 * i)).unwrap_or(0xdead_beef)).collect();
            dump_words(&format!("{label} va {va:#x}"), &w);
        };
        if let Ok(v) = std::env::var("SBC_GPU_DUMP") {
            for item in v.split(',') {
                let mut it = item.split(':');
                if let (Some(a), Some(n)) = (it.next(), it.next()) {
                    let (pds, usc) = (n.ends_with('p'), n.ends_with('u'));
                    if let (Ok(a), Ok(n)) = (u64::from_str_radix(a.trim_start_matches("0x"), 16), n.trim_end_matches(['p', 'u']).parse::<u64>()) {
                        // a dump is debugging output: at most 64 KiB of it per item
                        let n = n.min(16384);
                        if usc {
                            let b: Vec<u8> = (0..n).flat_map(|i| vm.read32(ram, a.wrapping_add(4 * i)).unwrap_or(0).to_le_bytes()).collect();
                            eprintln!("[gpu dump] usc {a:#x}:");
                            for l in crate::usc::disassemble(&b).lines() {
                                eprintln!("[gpu dump]   {l}");
                            }
                        } else if pds {
                            let w: Vec<u32> = (0..n).map(|i| vm.read32(ram, a.wrapping_add(4 * i)).unwrap_or(0)).collect();
                            eprintln!("[gpu dump] pds {a:#x}:");
                            for l in crate::pds::disassemble(&w).lines() {
                                eprintln!("[gpu dump]   {l}");
                            }
                        } else {
                            dump_va(&mut vm, ram, "dump", a, n);
                        }
                    }
                }
            }
        }
        if let (CCB_CMD_GEOM, [_, _, _, _, lo, hi, ..]) = (ty, words.as_slice()) {
            let stream = (*lo as u64 | (*hi as u64) << 32) & 0xff_ffff_fffc;
            dump_va(&mut vm, ram, "vdm stream", stream, 64);
        }
    }

    /// The UFOs (RGXFWIF_UFO: a firmware address and a value) of a DDK 1.19 fence or update
    /// command. An address with bit 0 set is a sync checkpoint's (`sync_checkpoint.c` adds 1 to
    /// its firmware address): a SYNC_CHECKPOINT_FW_OBJ whose ui32FwRefCount the firmware
    /// counts up for every fence and update it serves, which the driver waits for before it
    /// frees the checkpoint; an update also sets its ui32State. Other addresses are sync
    /// primitives, which an update sets. Fences are met (all earlier work is done).
    fn ddk_ufos(&mut self, ram: &mut FlatRam, body: u32, size: u32, update: bool) {
        for i in 0..size / 8 {
            let (addr, value) = (self.rd(ram, body.wrapping_add(8 * i)), self.rd(ram, body.wrapping_add(8 * i + 4)));
            if addr & 1 != 0 {
                let obj = addr & !3;
                if update {
                    self.wr(ram, obj, value);
                }
                let refs = self.rd(ram, obj.wrapping_add(4));
                self.wr(ram, obj.wrapping_add(4), refs.wrapping_add(1));
            } else if update {
                self.wr(ram, addr, value);
            }
        }
    }

    /// Whether to trace the next GPU job.
    fn job_trace(&self) -> bool {
        self.trace && (self.trace_jobs == 0 || self.jobs < self.trace_jobs)
    }

    /// Read a 32-bit word at a firmware address.
    pub fn fw_read(&self, ram: &FlatRam, fw_addr: u32) -> u32 {
        self.rd(ram, fw_addr)
    }

    /// Whether an interrupt to the host is due (and clear the request).
    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.irq)
    }
}

/// Trace: words as hex, eight per line.
fn dump_words(label: &str, w: &[u32]) {
    eprintln!("[gpu dump] {label} ({} words)", w.len());
    for (i, c) in w.chunks(8).enumerate() {
        let s: Vec<String> = c.iter().map(|v| format!("{v:08x}")).collect();
        eprintln!("[gpu dump]   +{:03x}: {}", 32 * i, s.join(" "));
    }
}

fn read32(ram: &FlatRam, pa: u64) -> Option<u32> {
    let o = pa.checked_sub(ram.base)? as usize;
    ram.mem.get(o..o.checked_add(4)?).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn read64(ram: &FlatRam, pa: u64) -> Option<u64> {
    let o = pa.checked_sub(ram.base)? as usize;
    ram.mem.get(o..o.checked_add(8)?).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAM with the driver's MIPS page table mapping firmware pages 0 and 1
    /// (0xC000_0000..0xC000_1FFF) to physical 0x4000 and 0x5000, and a running firmware
    /// whose kernel ring control, commands, return slots and OS data sit in page 0.
    fn setup() -> (Firmware, FlatRam) {
        let mut ram = FlatRam::new(0, 0x10000);
        ram.load(0x1010, &0x2000u64.to_le_bytes()).unwrap();
        ram.load(0x2000, &((4u32 << 6) | 2).to_le_bytes()).unwrap();
        ram.load(0x2004, &((5u32 << 6) | 2).to_le_bytes()).unwrap();
        let fw = Firmware {
            running: true,
            boot_data: 0x1000,
            kccb_ctl: FW_BASE,
            kccb: FW_BASE + 0x200,
            kccb_rtn: FW_BASE + 0x800,
            osdata: FW_BASE + 0xc00,
            ..Default::default()
        };
        (fw, ram)
    }

    fn put(fw: &Firmware, ram: &mut FlatRam, fw_addr: u32, v: u32) {
        fw.wr(ram, fw_addr, v);
    }

    #[test]
    fn kernel_ring_with_zero_wrap_mask_does_not_hang() {
        let (mut fw, mut ram) = setup();
        // write offset 1, read offset 0, wrap mask 0: the read offset can never advance
        put(&fw, &mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        put(&fw, &mut ram, FW_BASE + MAINLINE.ccb_wrap_mask, 0);
        fw.doorbell(&mut ram);
        assert_eq!(fw.commands, 1);
        assert_eq!(fw.gpu_faults, 1);
    }

    #[test]
    fn client_command_with_a_bad_size_is_skipped() {
        let (mut fw, mut ram) = setup();
        put(&fw, &mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        put(&fw, &mut ram, FW_BASE + MAINLINE.ccb_wrap_mask, 0xf);
        // a kick of context 0xC000_0300: client ring at 0xC000_1000, control at 0xC000_0400
        let (cmd, ctx, ctl, ccb) = (FW_BASE + 0x200, FW_BASE + 0x300, FW_BASE + 0x400, FW_BASE + 0x1000);
        put(&fw, &mut ram, cmd, KCCB_CMD_KICK);
        put(&fw, &mut ram, cmd + 8, ctx);
        put(&fw, &mut ram, cmd + 12, 0x40);
        put(&fw, &mut ram, cmd + 16, 0xfff);
        put(&fw, &mut ram, ctx + CTX_CCBCTL, ctl);
        put(&fw, &mut ram, ctx + CTX_CCB, ccb);
        // an UPDATE claiming ~4 GiB of operands
        put(&fw, &mut ram, ccb, CCB_CMD_UPDATE);
        put(&fw, &mut ram, ccb + 4, 0xffff_fff0);
        fw.doorbell(&mut ram);
        assert_eq!(fw.gpu_faults, 1);
        // the ring is consumed up to the write offset
        assert_eq!(fw.rd(&ram, ctl + CCCB_READ_OFFSET), 0x40);
    }

    /// Map firmware page `fw_addr` to physical `pa` in a page table of `log2`-sized pages at
    /// `pt` (contiguous), as the driver does.
    fn map(ram: &mut FlatRam, pt: u64, fw_addr: u32, pa: u64) {
        let entry = ((fw_addr - FW_BASE) as u64 >> 12) * 4;
        ram.load(pt + entry, &((((pa >> 12) as u32) << 6) | 2).to_le_bytes()).unwrap();
    }

    fn put_pa(ram: &mut FlatRam, pa: u64, v: u32) {
        ram.load(pa, &v.to_le_bytes()).unwrap();
    }

    /// DDK 1.19's set-up as StarFive builds it: a 32 MiB firmware heap whose page table is two
    /// 16 KiB pages (at 0x10000), the config subheap at its top (connection control at
    /// 0xC1FD_0000, OS init, system init), and the kernel ring, OS and system data and the
    /// alignment checks in the heap's first page. The boot data is at 0x1000.
    fn ddk_setup() -> (Firmware, FlatRam) {
        let mut ram = FlatRam::new(0, 0x40000);
        ram.load(0x1000 + BOOT_DATA_PT_ADDR, &0x10000u64.to_le_bytes()).unwrap();
        ram.load(0x1000 + BOOT_DATA_PT_ADDR + 8, &0x14000u64.to_le_bytes()).unwrap();
        put_pa(&mut ram, 0x1000 + BOOT_DATA_PT_LOG2_PAGE_SIZE, 14);
        put_pa(&mut ram, 0x1000 + BOOT_DATA_PT_NUM_PAGES, 2);
        for (fw, pa) in [(0xc1fd_0000, 0x20000), (0xc1fe_0000, 0x21000), (0xc1ff_0000, 0x22000), (FW_BASE, 0x23000), (FW_BASE + 0x1000, 0x24000)] {
            map(&mut ram, 0x10000, fw, pa);
        }
        let (osinit, sysinit) = (0x21000, 0x22000);
        put_pa(&mut ram, sysinit + DDK119.sysinit_marker as u64, 1);
        put_pa(&mut ram, sysinit + DDK119.sysinit_fw_sys_data as u64, FW_BASE + 0x800);
        put_pa(&mut ram, sysinit + ddk::SYSINIT_ALIGN_CHECKS as u64, FW_BASE + 0x1000);
        // the driver's part of the alignment checks: 25 entries
        put_pa(&mut ram, 0x24000, 25);
        put_pa(&mut ram, osinit + OSINIT_KCCB_CTL as u64, FW_BASE);
        put_pa(&mut ram, osinit + OSINIT_KCCB as u64, FW_BASE + 0x100);
        put_pa(&mut ram, osinit + OSINIT_KCCB_RTN as u64, FW_BASE + 0x700);
        put_pa(&mut ram, osinit + OSINIT_FW_OS_DATA as u64, FW_BASE + 0x400);
        // the kernel ring: 128 commands
        put_pa(&mut ram, 0x23000 + DDK119.ccb_wrap_mask as u64, 127);
        (Firmware { serve_ddk: true, ..Default::default() }, ram)
    }

    #[test]
    fn ddk_is_not_served_unless_asked() {
        let (_, mut ram) = ddk_setup();
        let mut fw = Firmware::default();
        fw.boot(&mut ram, 0x1000);
        assert!(!fw.running && !fw.ddk && fw.told_unserved);
        assert_eq!(fw.rd(&ram, 0xc1ff_0000 + DDK119.sysinit_firmware_started), 0);
    }

    #[test]
    fn a_firmware_that_served_ddk_keeps_serving_it() {
        // restored from a snapshot taken with SBC_GPU_DDK=1, in a run without it: the driver
        // powers the GPU off and on again
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        fw.serve_ddk = false;
        fw.running = false;
        put_pa(&mut ram, 0x22000 + DDK119.sysinit_firmware_started as u64, 0);
        fw.boot(&mut ram, 0x1000);
        assert!(fw.running && fw.ddk && fw.boots == 2);
        assert_eq!(fw.rd(&ram, 0xc1ff_0000 + DDK119.sysinit_firmware_started), 1);
    }

    #[test]
    fn ddk_boot_reports_started_and_compatible() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        assert!(fw.ddk && fw.running);
        assert_eq!(fw.config, 0xc1fd_0000);
        let (osinit, sysinit) = (0xc1fe_0000, 0xc1ff_0000);
        assert_eq!(fw.rd(&ram, sysinit + DDK119.sysinit_firmware_started), 1);
        assert_eq!(fw.rd(&ram, fw.config), CONNECTION_FW_ACTIVE);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x800 + SYSDATA_POW_STATE), POW_IDLE);
        let c = osinit + ddk::OSINIT_COMP_CHECKS;
        assert_eq!(fw.rd(&ram, c + ddk::COMP_UPDATED), 1);
        assert_eq!(fw.rd(&ram, c + ddk::COMP_DDK_BUILD), 6_345_021);
        assert_eq!(fw.rd(&ram, c + ddk::COMP_DDK_VERSION), 0x0001_0013);
        assert_eq!(fw.rd(&ram, c + ddk::COMP_FW_PROCESSOR_VERSION), 1);
        for bvnc in [c + ddk::COMP_HW_BVNC, c + ddk::COMP_FW_BVNC] {
            assert_eq!(fw.rd(&ram, bvnc), ddk::COMPCHECKS_LAYOUT_VERSION);
            let packed = fw.rd(&ram, bvnc + 8) as u64 | (fw.rd(&ram, bvnc + 12) as u64) << 32;
            assert_eq!(packed, crate::firmware::PACKED_BVNC);
        }
        // the client's alignment checks follow the driver's 25 entries
        let um = FW_BASE + 0x1000 + 4 * 26;
        assert_eq!(fw.rd(&ram, um), 43);
        assert_eq!(fw.rd(&ram, um + 4), 448);
        assert_eq!(fw.rd(&ram, um + 4 * 43), 8);
    }

    #[test]
    fn ddk_power_off_request() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        // the power sync primitive, and a power-off request in slot 0
        fw.wr(&mut ram, FW_BASE + 0x400 + DDK119.osdata_power_sync, FW_BASE + 0x600);
        fw.wr(&mut ram, FW_BASE + 0x100, ddk::KCCB_CMD_POW);
        fw.wr(&mut ram, FW_BASE + 0x108, ddk::POW_OFF_REQ);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        fw.doorbell(&mut ram);
        assert_eq!(fw.rd(&ram, FW_BASE + DDK119.ccb_read_offset), 1);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x700), RTN_EXECUTED);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x400 + DDK119.osdata_kccb_cmds_executed), 1);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x400 + OSDATA_INTERRUPT_COUNT), 1);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x600), 1);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x800 + SYSDATA_POW_STATE), POW_OFF);
        assert!(!fw.running && fw.take_interrupt());
    }

    #[test]
    fn ddk_updates_signal_sync_checkpoints_and_count_references() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        // a context (0xC000_0200) whose client ring (control 0xC000_0300) is at 0xC000_1100
        let (ctx, ctl, ccb) = (FW_BASE + 0x200, FW_BASE + 0x300, FW_BASE + 0x1100);
        fw.wr(&mut ram, ctx + CTX_CCBCTL, ctl);
        fw.wr(&mut ram, ctx + CTX_CCB, ccb);
        // a fence on checkpoint 0xC000_0A00, then an update of it and of a sync primitive at
        // 0xC000_0B00
        let (chk, prim) = (FW_BASE + 0xa00, FW_BASE + 0xb00);
        let cmds = [
            (CCB_CMD_FENCE, vec![(chk + 1, 0)]),
            (CCB_CMD_UPDATE, vec![(chk + 1, 0x519), (prim, 7)]),
        ];
        let mut off = 0;
        for (ty, ufos) in cmds {
            fw.wr(&mut ram, ccb + off, ty);
            fw.wr(&mut ram, ccb + off + 4, 8 * ufos.len() as u32);
            for (i, (a, v)) in ufos.iter().enumerate() {
                fw.wr(&mut ram, ccb + off + 16 + 8 * i as u32, *a);
                fw.wr(&mut ram, ccb + off + 20 + 8 * i as u32, *v);
            }
            off += 16 + 8 * ufos.len() as u32;
        }
        // the kick: KCCB slot 0
        fw.wr(&mut ram, FW_BASE + 0x100, KCCB_CMD_KICK);
        fw.wr(&mut ram, FW_BASE + 0x108, ctx);
        fw.wr(&mut ram, FW_BASE + 0x10c, off);
        fw.wr(&mut ram, FW_BASE + 0x110, 0x3ff);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        fw.doorbell(&mut ram);
        assert_eq!(fw.rd(&ram, ctl + CCCB_READ_OFFSET), off);
        assert_eq!((fw.rd(&ram, chk), fw.rd(&ram, chk + 4)), (0x519, 2));
        assert_eq!(fw.rd(&ram, prim), 7);
        assert_eq!(fw.gpu_faults, 0);
    }

    #[test]
    fn ddk_alignment_checks_with_a_bad_length_are_not_followed() {
        // within the 128 client entries' room, and far beyond it: neither is the driver's 25
        for km in [120, 0xffff_fff0] {
            let (mut fw, mut ram) = ddk_setup();
            put_pa(&mut ram, 0x24000, km);
            fw.boot(&mut ram, 0x1000);
            assert!(fw.running);
            assert_eq!(fw.rd(&ram, FW_BASE + 0x1000 + 4 * 26), 0);
            assert_eq!(fw.rd(&ram, FW_BASE + 0x1000 + 4 * 122), 0);
        }
    }

    #[test]
    fn ddk_is_told_by_its_heap_when_both_markers_read_one() {
        // DDK 1.19's system init has ordinary data at mainline's marker offset
        let (mut fw, mut ram) = ddk_setup();
        put_pa(&mut ram, 0x22000 + MAINLINE.sysinit_marker as u64, 1);
        fw.boot(&mut ram, 0x1000);
        assert!(fw.ddk && fw.running);
        assert_eq!(fw.rd(&ram, 0xc1ff_0000 + DDK119.sysinit_firmware_started), 1);
    }

    #[test]
    fn ddk_kernel_ring_slots_are_the_size_its_control_block_names() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        fw.wr(&mut ram, FW_BASE + 0x400 + DDK119.osdata_power_sync, FW_BASE + 0x600);
        // 96-byte slots: a power-off request in slot 1
        fw.wr(&mut ram, FW_BASE + DDK_CCB_CMD_SIZE, 96);
        fw.wr(&mut ram, FW_BASE + DDK119.ccb_read_offset, 1);
        fw.wr(&mut ram, FW_BASE + 0x100 + 96, ddk::KCCB_CMD_POW);
        fw.wr(&mut ram, FW_BASE + 0x108 + 96, ddk::POW_OFF_REQ);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 2);
        fw.doorbell(&mut ram);
        assert_eq!(fw.rd(&ram, FW_BASE + 0x800 + SYSDATA_POW_STATE), POW_OFF);
        assert!(!fw.running);
    }

    #[test]
    fn power_requests_that_keep_the_state_and_a_cancelled_forced_idle() {
        for ddk in [false, true] {
            let (mut fw, mut ram) = setup();
            fw.ddk = ddk;
            fw.sysdata = FW_BASE + 0xe00;
            let cmd = FW_BASE + 0x200;
            let req = |fw: &Firmware, ram: &mut FlatRam, kind: u32, arg: u32| {
                fw.wr(ram, cmd + 8, kind);
                fw.wr(ram, cmd + 12, arg);
                fw.power_request(ram, cmd)
            };
            assert_eq!(req(&fw, &mut ram, ddk::POW_FORCED_IDLE_REQ, ddk::POWER_FORCE_IDLE), Some(POW_FORCED_IDLE));
            // cancelling forced idle (RGXFWIF_POWER_CANCEL_FORCED_IDLE, 2)
            assert_eq!(req(&fw, &mut ram, ddk::POW_FORCED_IDLE_REQ, 2), Some(POW_IDLE));
            // a change of the powered units or of the APM latency
            assert_eq!(req(&fw, &mut ram, 3, 1), None);
            assert_eq!(req(&fw, &mut ram, 4, 1), None);
            assert_eq!(req(&fw, &mut ram, ddk::POW_OFF_REQ, 0), Some(POW_OFF));
        }
    }

    #[test]
    fn ddk_rmw_updates_and_compute_jobs_are_counted_as_not_run() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        let (ctx, ctl, ccb) = (FW_BASE + 0x200, FW_BASE + 0x300, FW_BASE + 0x1100);
        fw.wr(&mut ram, ctx + CTX_CCBCTL, ctl);
        fw.wr(&mut ram, ctx + CTX_CCB, ccb);
        let mut off = 0;
        // ... and task commands other than the graphics jobs: TQ_TDM, TQ_2D, NULL
        for ty in [DDK_CCB_CMD_RMW_UPDATE, CCB_CMD_CDM, DDK_CCB_CMD_UNFENCED_RMW_UPDATE, 0x2abc_80ce, 0x2abc_80d0, 0x2abc_80d2] {
            fw.wr(&mut ram, ccb + off, ty);
            fw.wr(&mut ram, ccb + off + 4, 8);
            fw.wr(&mut ram, ccb + off + 16, FW_BASE + 0xb00);
            fw.wr(&mut ram, ccb + off + 20, 5);
            off += 24;
        }
        fw.wr(&mut ram, FW_BASE + 0x100, KCCB_CMD_KICK);
        fw.wr(&mut ram, FW_BASE + 0x108, ctx);
        fw.wr(&mut ram, FW_BASE + 0x10c, off);
        fw.wr(&mut ram, FW_BASE + 0x110, 0x3ff);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        fw.doorbell(&mut ram);
        assert_eq!(fw.rd(&ram, ctl + CCCB_READ_OFFSET), off);
        assert_eq!(fw.unrun_jobs, 6);
        assert_eq!(fw.jobs, 0);
        assert_eq!(fw.rd(&ram, FW_BASE + 0xb00), 0);
    }

    #[test]
    fn a_ddk_abort_drops_its_scene() {
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        let (ctx, ctl, ccb) = (FW_BASE + 0x200, FW_BASE + 0x300, FW_BASE + 0x1100);
        fw.wr(&mut ram, ctx + CTX_CCBCTL, ctl);
        fw.wr(&mut ram, ctx + CTX_CCB, ccb);
        let hwrt = 0xc002_b600;
        fw.gfx.scenes.insert(hwrt, crate::gfx::Scene::default());
        fw.gfx.scenes.insert(hwrt + 0x100, crate::gfx::Scene::default());
        fw.wr(&mut ram, ccb, DDK_CCB_CMD_ABORT);
        fw.wr(&mut ram, ccb + 4, 8);
        fw.wr(&mut ram, ccb + 20, hwrt);
        fw.wr(&mut ram, FW_BASE + 0x100, KCCB_CMD_KICK);
        fw.wr(&mut ram, FW_BASE + 0x108, ctx);
        fw.wr(&mut ram, FW_BASE + 0x10c, 24);
        fw.wr(&mut ram, FW_BASE + 0x110, 0x3ff);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        fw.doorbell(&mut ram);
        assert_eq!(fw.rd(&ram, ctl + CCCB_READ_OFFSET), 24);
        assert!(!fw.gfx.scenes.contains_key(&hwrt) && fw.gfx.scenes.contains_key(&(hwrt + 0x100)));
        assert_eq!((fw.unrun_jobs, fw.gpu_faults), (0, 0));
    }

    #[test]
    fn ddk_graphics_jobs_run_with_their_own_layouts() {
        // a geometry job of the wrong size is a GPU fault, not a skipped command: it went to
        // the DDK geometry decoder (RGXFWIF_CMDTA, 64 bytes)
        let (mut fw, mut ram) = ddk_setup();
        fw.boot(&mut ram, 0x1000);
        let (ctx, ctl, ccb) = (FW_BASE + 0x200, FW_BASE + 0x300, FW_BASE + 0x1100);
        fw.wr(&mut ram, ctx + CTX_CCBCTL, ctl);
        fw.wr(&mut ram, ctx + CTX_CCB, ccb);
        fw.wr(&mut ram, ccb, CCB_CMD_GEOM);
        fw.wr(&mut ram, ccb + 4, 8);
        fw.wr(&mut ram, FW_BASE + 0x100, KCCB_CMD_KICK);
        fw.wr(&mut ram, FW_BASE + 0x108, ctx);
        fw.wr(&mut ram, FW_BASE + 0x10c, 24);
        fw.wr(&mut ram, FW_BASE + 0x110, 0x3ff);
        fw.wr(&mut ram, FW_BASE + CCB_WRITE_OFFSET, 1);
        fw.doorbell(&mut ram);
        assert_eq!((fw.jobs, fw.unrun_jobs, fw.gpu_faults), (1, 0, 1));
        assert_eq!(fw.rd(&ram, ctl + CCCB_READ_OFFSET), 24);
    }

    #[test]
    fn mainline_boot_is_found_at_the_top_of_its_16_mib_heap() {
        // mainline's page table: four 4 KiB pages (at 0x10000..), its structures at the top
        let mut ram = FlatRam::new(0, 0x40000);
        for i in 0..4u64 {
            ram.load(0x1000 + BOOT_DATA_PT_ADDR + 8 * i, &(0x10000 + 0x1000 * i).to_le_bytes()).unwrap();
        }
        for (fw, pa) in [(0xc0fd_0000, 0x20000), (0xc0fe_0000, 0x21000), (0xc0ff_0000, 0x22000)] {
            map(&mut ram, 0x10000, fw, pa);
        }
        put_pa(&mut ram, 0x22000 + MAINLINE.sysinit_marker as u64, 1);
        let mut fw = Firmware::default();
        fw.boot(&mut ram, 0x1000);
        assert!(fw.running && !fw.ddk);
        assert_eq!(fw.config, 0xc0fd_0000);
        assert_eq!(fw.rd(&ram, 0xc0ff_0000 + MAINLINE.sysinit_firmware_started), 1);
        assert_eq!(fw.rd(&ram, 0xc0fd_0000), CONNECTION_FW_ACTIVE);
    }

    #[test]
    fn unknown_page_table_geometry_is_taken_as_mainline() {
        let mut ram = FlatRam::new(0, 0x2000);
        put_pa(&mut ram, 0x1000 + BOOT_DATA_PT_LOG2_PAGE_SIZE, 31);
        put_pa(&mut ram, 0x1000 + BOOT_DATA_PT_NUM_PAGES, 99);
        assert_eq!(Firmware::pt_geometry(&ram, 0x1000), (12, 4));
    }
}

emu_core::snap_struct!(Firmware {
    running, ddk, boot_data, pt_log2_page_size, pt_pages, config, kccb_ctl, kccb, kccb_rtn, osdata, sysdata, irq, boots, commands, jobs,
    invocations, gpu_faults, unrun_jobs, gfx,
} skip { trace, trace_jobs, serve_ddk, told_unserved });
