use arm_a64::sysreg::key;
use emu_core::{Bus, Stop};
use rk3588::{gic::{Gic, IAR, EOIR, DIR, PMR, CTLR, GROUP1}, uart::Uart, Machine, UART_IRQ, GICD, GICR};

fn enabled_gic() -> Gic {
    let mut g=Gic::default();
    g.dist_write(0,0x12);
    g.redist_write(0x14,0);
    g.redist_write(0x10080,u32::MAX);
    g.redist_write(0x10100,u32::MAX);
    g.dist_write(0x80+((UART_IRQ/32)*4) as u64,u32::MAX);
    g.dist_write(0x100+((UART_IRQ/32)*4) as u64,1<<(UART_IRQ%32));
    g.sys_write(PMR,0xf0);g.sys_write(GROUP1,1);
    g
}

#[test]
fn gic_level_irq_requires_deactivation_and_respects_masks() {
    let mut g=enabled_gic();
    g.sys_write(CTLR,2); // split EOI/deactivate as used by Linux
    g.set_line(UART_IRQ,true);
    assert!(g.irq());
    assert_eq!(g.sys_read(IAR),Some(UART_IRQ as u64));
    assert!(!g.irq());
    g.sys_write(EOIR,UART_IRQ as u64);
    assert!(!g.irq(),"EOI alone must not deactivate in split mode");
    g.sys_write(DIR,UART_IRQ as u64);
    assert!(g.irq(),"asserted level must re-pend");
    g.sys_write(PMR,0x80);assert!(!g.irq());
    g.sys_write(PMR,0xf0);assert!(g.irq());
    g.dist_write(0x180+((UART_IRQ/32)*4) as u64,1<<(UART_IRQ%32));
    assert!(!g.irq());
}

#[test]
fn gic_priority_preemption_and_edge_latching() {
    let mut g=enabled_gic();
    g.redist_write(0x10418,0x40a0_a0a0); // PPI27 priority 0x40
    g.set_line(UART_IRQ,true);
    assert_eq!(g.sys_read(IAR),Some(UART_IRQ as u64));
    g.set_line(27,true);
    assert_eq!(g.sys_read(IAR),Some(27));
    g.set_line(27,false);
    g.sys_write(EOIR,27);assert!(!g.irq());
    g.set_line(UART_IRQ,false);g.sys_write(EOIR,UART_IRQ as u64);
    g.redist_write(0x10c04,2 << ((27-16)*2));
    g.set_line(27,true);g.set_line(27,false);
    assert_eq!(g.sys_read(IAR),Some(27),"short edge remains latched");
    g.sys_write(EOIR,27);assert_eq!(g.sys_read(IAR),Some(1023));
    g.sys_write(key(3,0,12,11,5),(3<<24)|1); // SGI3 to affinity 0
    assert_eq!(g.sys_read(IAR),Some(3));
}

#[test]
fn uart_divisor_fifo_loopback_and_interrupt_acknowledge() {
    let mut u=Uart::default();
    u.write(12,0x80);u.write(0,13);u.write(4,1);
    assert_eq!(u.read(0),13);assert_eq!(u.read(4),1);assert!(u.out.is_empty());
    u.write(12,3);u.write(8,1);u.write(4,3);
    assert!(u.irq());assert_eq!(u.read(8),0xc2);assert!(!u.irq());
    for b in 0..64 {assert!(u.input(b));}
    assert!(!u.input(64));assert!(u.irq());assert_eq!(u.read(8),0xc4);
    for b in 0..64 {assert_eq!(u.read(0),b);}
    assert!(!u.irq());
    u.write(16,0x1f);assert_eq!(u.read(24),0xf0);
    u.write(0,b'x' as u32);assert_eq!(u.read(0),b'x' as u32);assert!(u.out.is_empty());
    u.write(16,0);u.write(0,b'y' as u32);assert_eq!(u.out,b"y");
    u.write(8,7);assert_eq!(u.read(0x84),0);
}

#[test]
fn byte_priorities_and_64bit_affinity_registers() {
    let mut m=Machine::new(128<<20).unwrap();
    m.soc.write32(GICD+0x420,0xa0a0_a0a0).unwrap();
    m.soc.write8(GICD+0x421,0x47).unwrap();
    assert_eq!(m.soc.read32(GICD+0x420).unwrap(),0xa0a0_40a0);
    assert_eq!(m.soc.read64(GICR+8).unwrap(),0x10); // affinity 0, last redistributor
    m.soc.write64(GICD+0x6000+UART_IRQ as u64*8,0x100_0000_0000).unwrap();
    assert_eq!(m.soc.read64(GICD+0x6000+UART_IRQ as u64*8).unwrap(),0x100_0000_0000);
}

#[test]
fn timer_wakes_waiting_core_at_24mhz() {
    let mut m=Machine::new(128<<20).unwrap();m.soc.gic=enabled_gic();
    m.cpus[0].pc=0x80000;
    m.soc.ram[0x80000..0x80004].copy_from_slice(&0xd503207fu32.to_le_bytes()); // WFI
    m.cpus[0].sys.vtimer.ctl=1;m.cpus[0].sys.vtimer.cval=24_000;
    let Stop::Idle(deadline)=m.run(100) else {panic!("expected WFI idle")};
    assert_eq!(deadline,1_000_000);
    m.idle_until(deadline-1);assert!(!m.cpus[0].irq);
    m.idle_until(deadline);assert!(m.cpus[0].irq);
    assert_eq!(m.soc.gic.sys_read(IAR),Some(27));
}

#[test]
fn boot_rejects_invalid_layout_without_panicking() {
    assert!(Machine::new(1).is_err());
    let mut m=Machine::new(128<<20).unwrap();
    let mut image=vec![0;64];image[56..60].copy_from_slice(b"ARMd");
    image[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(rk3588::boot::boot_linux(&mut m,&image,None,"").is_err());
}

#[test]
fn private_banks_are_isolated_and_byte_clear_is_write_one() {
    let mut m=Machine::new(128<<20).unwrap();
    m.soc.write32(GICR+0x10100,0xffff).unwrap();
    m.soc.write8(GICR+0x10180,1).unwrap();
    assert_eq!(m.soc.read32(GICR+0x10100).unwrap(),0xfffe);
    m.soc.write32(GICD+0x100,u32::MAX).unwrap();
    assert_eq!(m.soc.read32(GICD+0x100).unwrap(),0);
    assert_eq!(m.soc.read32(GICR+0x10100).unwrap(),0xfffe);
    m.soc.write32(GICD+0x420,0x20202020).unwrap();
    m.soc.write32(GICR+0x10420,0xffffffff).unwrap();
    assert_eq!(m.soc.read32(GICD+0x420).unwrap(),0x20202020);
}
#[test]
fn uart_reset_preserves_unread_output() {
    let mut u=Uart::default();u.write(0,b'A' as u32);u.write(0x88,1);u.write(0,b'B' as u32);
    assert_eq!(u.out,b"AB");
}

#[test]
fn gmac_partial_writes_preserve_neighbors_and_idle_does_not_poll_local_network() {
    let mut m=Machine::new(128<<20).unwrap();
    m.soc.write32(rk3588::GMAC+0x1134,0x12345678).unwrap();
    m.soc.write8(rk3588::GMAC+0x1135,0xab).unwrap();
    assert_eq!(m.soc.read32(rk3588::GMAC+0x1134).unwrap(),0x1234ab78);
    m.connect_network(false,false);
    m.soc.ram[..4].copy_from_slice(&0xd503207fu32.to_le_bytes());
    m.cpus[0].pc=0;
    let Stop::Idle(deadline)=m.run(10) else {panic!("expected WFI")};
    assert!(deadline-m.now()>1_000_000);
}

/// Enable PE `pe`'s CPU interface and redistributor and all SGIs/PPIs on it.
fn enable_pe(g: &mut Gic, pe: usize) {
    let f = pe as u64 * rk3588::gic::FRAME;
    g.redist_write(f+0x14,0);
    g.redist_write(f+0x10080,u32::MAX);
    g.redist_write(f+0x10100,u32::MAX);
    g.cur=pe; g.sys_write(PMR,0xf0); g.sys_write(GROUP1,1);
}

#[test]
fn eight_redistributors_report_core_affinities() {
    let g=Gic::with_cpus(8);
    for pe in 0..8u64 {
        let f=pe*rk3588::gic::FRAME;
        let typer=g.redist_read(f+8) as u64 | (g.redist_read(f+12) as u64) << 32;
        assert_eq!(typer>>32,pe<<8,"Aff1 = core");
        assert_eq!((typer>>8)&0xffff,pe,"processor number");
        assert_eq!(typer&0x10!=0,pe==7,"Last only on the final frame");
    }
    assert_eq!((g.dist_read(4)>>5)&7,7,"GICD_TYPER.CPUNumber");
}

#[test]
fn sgis_reach_only_their_targets() {
    let mut g=Gic::with_cpus(8);
    g.dist_write(0,0x12);
    for pe in 0..8 { enable_pe(&mut g,pe); }
    g.cur=0;
    g.sys_write(rk3588::gic::SGI1R,(1<<24)|(5<<16)|1); // SGI1 to Aff1=5 (core 5)
    assert_eq!((0..8).filter(|&k|g.irq_out(k)).collect::<Vec<_>>(),[5]);
    g.cur=5; assert_eq!(g.sys_read(IAR),Some(1)); g.sys_write(EOIR,1);
    g.cur=2;
    g.sys_write(rk3588::gic::SGI1R,(2<<24)|(1<<40)); // IRM: everyone but core 2
    assert_eq!((0..8).filter(|&k|g.irq_out(k)).collect::<Vec<_>>(),[0,1,3,4,5,6,7]);
}

#[test]
fn spis_follow_their_affinity_route() {
    let mut g=Gic::with_cpus(8);
    g.dist_write(0,0x12);
    for pe in 0..8 { enable_pe(&mut g,pe); }
    g.dist_write(0x80+((UART_IRQ/32)*4) as u64,u32::MAX);
    g.dist_write(0x100+((UART_IRQ/32)*4) as u64,1<<(UART_IRQ%32));
    g.dist_write(0x6000+UART_IRQ as u64*8,6<<8); // to core 6
    g.set_line(UART_IRQ,true);
    assert_eq!((0..8).filter(|&k|g.irq_out(k)).collect::<Vec<_>>(),[6]);
    g.dist_write(0x6000+UART_IRQ as u64*8,1<<31); // IRM: any core; the first to acknowledge takes it
    assert!((0..8).all(|k|g.irq_out(k)));
    g.cur=3; assert_eq!(g.sys_read(IAR),Some(UART_IRQ as u64));
    assert!((0..8).all(|k|!g.irq_out(k)),"active on core 3");
}

#[test]
fn psci_cpu_on_starts_a_big_core_with_its_identity() {
    let mut m=Machine::with_cpus(128<<20,8).unwrap();
    // core 0: CPU_ON(0x400, entry 0x90000, context 0x1234) by SMC, then WFI
    let code=[0xd2800060u32 /* movz x0,#3 */, 0xf2b08000 /* movk x0,#0x8400,lsl16 */, 0xd2808001 /* movz x1,#0x400 */,
        0xd2920002 /* movz x2,#0x9000 */, 0xd37cec42 /* lsl x2,x2,#4 */, 0xd2824683 /* movz x3,#0x1234 */, 0xd4000003 /* smc */, 0xd503207f /* wfi */];
    for (i,w) in code.iter().enumerate() { m.soc.ram[0x80000+i*4..0x80004+i*4].copy_from_slice(&w.to_le_bytes()); }
    // core 4: read MPIDR_EL1 and MIDR_EL1 into x1/x2, then WFI
    for (i,w) in [0xd53800a1u32 /* mrs x1,mpidr_el1 */, 0xd5380002 /* mrs x2,midr_el1 */, 0xd503207f].iter().enumerate() { m.soc.ram[0x90000+i*4..0x90004+i*4].copy_from_slice(&w.to_le_bytes()); }
    m.cpus[0].pc=0x80000; m.cpus[0].el=1;
    let _=m.run(1000);
    assert_eq!(m.cpus[0].x[0],0,"CPU_ON succeeded");
    assert_eq!(m.state[4],rk3588::CoreState::Wfi);
    assert_eq!(m.cpus[4].x[0],0x1234);
    assert_eq!(m.cpus[4].x[1],0x8100_0400);
    assert_eq!(m.cpus[4].x[2],0x414f_d0b0,"Cortex-A76");
    assert!(m.state.iter().enumerate().all(|(k,s)|k==0||k==4||*s==rk3588::CoreState::Off));
}

#[test]
fn hdmi_framebuffer_is_handed_over_and_reserved() {
    use rk3588::display::{framebuffer_addr, Mode};
    let mut m=Machine::new(256<<20).unwrap();
    m.enable_hdmi(Mode::find(1920,1080).unwrap());
    let mut image=vec![0;4096];image[56..60].copy_from_slice(b"ARMd");
    rk3588::boot::boot_linux(&mut m,&image,None,"").unwrap();
    let addr=framebuffer_addr(256<<20);
    let has=|s:&[u8]|m.dtb.windows(s.len()).any(|w|w==s);
    assert!(has(b"simple-framebuffer") && has(b"x8r8g8b8") && has(b"no-map"));
    assert!(has(format!("framebuffer@{addr:x}").as_bytes()));
    assert_eq!(m.soc.display.shown_size(),Some((1920,1080)));
    let mut plain=Machine::new(256<<20).unwrap();
    rk3588::boot::boot_linux(&mut plain,&image,None,"").unwrap();
    assert!(!plain.dtb.windows(18).any(|w|w==b"simple-framebuffer"),"no HDMI, no handoff");
}

#[test]
fn initrd_stays_below_the_hdmi_framebuffer() {
    use rk3588::display::Mode;
    let mut image=vec![0;4096];image[56..60].copy_from_slice(b"ARMd");
    // 128 MiB: the framebuffer starts at 112 MiB, the initrd at 64 MiB, so 48 MiB fit
    let initrd=vec![0;49<<20];
    let mut m=Machine::new(128<<20).unwrap();
    m.enable_hdmi(Mode::find(1280,720).unwrap());
    assert!(rk3588::boot::boot_linux(&mut m,&image,Some(&initrd),"").is_err());
    let mut plain=Machine::new(128<<20).unwrap();
    rk3588::boot::boot_linux(&mut plain,&image,Some(&initrd),"").unwrap();
}

#[test]
fn usb_host_is_a_platform_xhci_with_keyboard_and_tablet() {
    let mut m=Machine::new(128<<20).unwrap();
    assert_eq!(m.soc.read32(rk3588::XHCI).unwrap()>>16,0x0100,"HCIVERSION 1.0");
    assert_eq!(m.soc.xhci.attached(),[emu_core::usb::DevId::Keyboard,emu_core::usb::DevId::Tablet]);
    let dt=rk3588::boot::device_tree(128<<20,"",None,false);
    assert!(dt.windows(12).any(|w|w==b"generic-xhci"));
}

#[test]
fn m2_slot_is_an_ecam_host_with_an_intx_nvme() {
    let mut m=Machine::new(128<<20).unwrap();
    assert_eq!(m.soc.read32(rk3588::pcie::ECAM).unwrap(),u32::MAX,"empty slot");
    m.attach_nvme(Box::new(emu_core::disk::MemDisk(vec![0u8;1<<20])));
    assert_eq!(m.soc.read32(rk3588::pcie::ECAM).unwrap(),0x0001_fffd);
    let dt=rk3588::boot::device_tree(128<<20,"",None,false);
    assert!(dt.windows(21).any(|w|w==b"pci-host-ecam-generic"));
    // a 16-bit write to the status register (clearing error bits) keeps the command register
    let ecam=rk3588::pcie::ECAM;
    m.soc.write32(ecam+4,6).unwrap();
    m.soc.write16(ecam+6,0xf900).unwrap();
    assert_eq!(m.soc.read32(ecam+4).unwrap()&0xffff,6,"memory decode and bus mastering stay on");
    m.soc.write8(ecam+0x3c,42).unwrap();
    m.soc.write8(ecam+0x3d,0).unwrap();
    assert_eq!(m.soc.read32(ecam+0x3c).unwrap()&0xff,42,"interrupt line kept");
}

#[test]
fn hdmi_audio_dma_feeds_i2s5_at_the_sample_rate() {
    use rk3588::audio::{DMAC2, I2S5};
    let mut m=Machine::new(128<<20).unwrap();
    m.soc.audio.capture(false,true);
    // Linux's microcode for 4 bursts of 8 words from 0x2000 to I2S5's TXDR (request 2), SEV 0
    let mut prog=Vec::new();
    let ccr:u32=1|2<<1|7<<4|2<<15|7<<18;
    prog.extend_from_slice(&[0xbc,1]);prog.extend_from_slice(&ccr.to_le_bytes());
    prog.extend_from_slice(&[0xbc,0]);prog.extend_from_slice(&0x2000u32.to_le_bytes());
    prog.extend_from_slice(&[0xbc,2]);prog.extend_from_slice(&((I2S5+0x24) as u32).to_le_bytes());
    prog.extend_from_slice(&[0x22,3]);
    let body=prog.len();
    prog.extend_from_slice(&[0x32,2<<3,0x07,0x2b,2<<3]);
    let back=(prog.len()-body) as u8;
    prog.extend_from_slice(&[0x38|0x10|0x04,back,0x34,0,0x00]);
    m.soc.ram[0x1000..0x1000+prog.len()].copy_from_slice(&prog);
    for k in 0..32u32 { m.soc.ram[0x2000+4*k as usize..][..4].copy_from_slice(&((k<<16)|k).to_le_bytes()); }
    // 48 kHz master from 98.304 MHz: bclk = MCLK / 32, 64 bits a frame; 16-bit stereo
    for (off,v) in [(0x38,31),(0x08,63),(0x00,15),(0x10,1<<8|16),(0x1c,1)] { m.soc.write32(I2S5+off,v).unwrap(); }
    m.soc.write32(DMAC2+0x20,1).unwrap();
    m.soc.write32(DMAC2+0xd08,0xa0<<16).unwrap();
    m.soc.write32(DMAC2+0xd0c,0x1000).unwrap();
    m.soc.write32(DMAC2+0xd04,0).unwrap();
    let period=1_000_000_000/48_000;
    m.soc.service(32*period+1);
    let i=&m.soc.audio.i2s5;
    assert_eq!((i.rate,i.frames,i.underruns),(48_000,32,0));
    assert_eq!(&i.out[..6],&[0,0,1,1,2,2]);
    assert_eq!(&i.out[62..],&[31,31]);
    assert!(m.soc.audio.dmac[1].irq(0),"SEV 0 at the end of the transfer");
    // while that interrupt waits for the guest (which starts the next period from its
    // handler), the FIFO runs dry and the clock holds instead of underrunning
    m.soc.service(200*period);
    let i=&m.soc.audio.i2s5;
    assert_eq!((i.frames,i.underruns),(32,0));
    // the guest takes the interrupt and does not go on: now silence goes out
    m.soc.write32(DMAC2+0x2c,1).unwrap();
    m.soc.service(210*period);
    assert!(m.soc.audio.i2s5.underruns>0);
    let dt=rk3588::boot::device_tree(128<<20,"",None,false);
    let has=|s:&[u8]|dt.windows(s.len()).any(|w|w==s);
    assert!(has(b"dma-controller@fed10000") && has(b"rockchip,rk3588-i2s-tdm") && has(b"linux,spdif-dit") && has(b"hdmi0-sound") && has(b"arm,pl330"));
}

#[test]
fn es8388_answers_on_i2c6() {
    use rk3588::audio::I2C6;
    let mut m=Machine::new(128<<20).unwrap();
    // rk3x: START, then address 0x10 (write), register 0x2e, value 0x1e; STOP
    m.soc.write32(I2C6+0x18,0x7f).unwrap();
    m.soc.write32(I2C6,1|1<<6|1<<3).unwrap();
    m.soc.write32(I2C6,1|1<<6).unwrap();
    m.soc.write32(I2C6+0x100,0x10<<1|0x2e<<8|0x1e<<16).unwrap();
    m.soc.write32(I2C6+0x10,3).unwrap();
    assert_eq!(m.soc.read32(I2C6+0x1c).unwrap()&(1<<2|1<<6),1<<2,"MBTF, no NAK");
    m.soc.write32(I2C6,1|1<<6|1<<4).unwrap();
    assert_eq!(m.soc.audio.codec().regs[0x2e],0x1e);
    let dt=rk3588::boot::device_tree(128<<20,"",None,false);
    assert!(dt.windows(14).any(|w|w==b"everest,es8388") && dt.windows(15).any(|w|w==b"rockchip,es8388"));
}

#[test]
fn hdmi_display_chain_for_rockchipdrm() {
    use rk3588::{display::Mode, grf, scmi, vop2};
    let mut m=Machine::new(256<<20).unwrap();
    m.enable_hdmi(Mode::MODES[0]);
    let mut image=vec![0;4096];image[56..60].copy_from_slice(b"ARMd");
    rk3588::boot::boot_linux(&mut m,&image,None,"").unwrap();
    let has=|s:&[u8]|m.dtb.windows(s.len()).any(|w|w==s);
    for s in [&b"rockchip,rk3588-vop"[..],b"rockchip,display-subsystem",b"rockchip,rk3588-dw-hdmi-qp",b"rockchip,rk3588-hdptx-phy",b"arm,scmi-smc",b"arm,scmi-shmem"] { assert!(has(s),"{}",String::from_utf8_lossy(s)); }
    assert!(!has(b"linux,spdif-dit"),"HDMI audio goes to the transmitter's codec");
    // an SCMI rate set through the shared memory, as Linux's SMC transport sends it
    let sh=scmi::SHMEM as usize;
    assert_eq!(m.soc.ram[sh+4],1,"channel free at boot");
    let msg=[0x10u32,(0x14<<10)|5,0,scmi::clk::DCLK_VP0,148_500_000,0];
    for (i,w) in msg.iter().enumerate() { m.soc.ram[sh+0x14+4*i..][..4].copy_from_slice(&w.to_le_bytes()); }
    m.soc.scmi_call();
    assert_eq!(&m.soc.ram[sh+0x1c..sh+0x20],&[0;4],"SUCCESS");
    assert_eq!(m.soc.scmi.rate(scmi::clk::DCLK_VP0),148_500_000);
    // VOP2 identifies itself; the PHY's PLL locks once enabled
    assert_eq!(m.soc.read32(vop2::BASE+4).unwrap(),0x4017_6786);
    assert_eq!(m.soc.read32(grf::HDPTXPHY0_GRF+0x80).unwrap(),0);
    m.soc.write32(grf::HDPTXPHY0_GRF,0x0080_0080).unwrap();
    assert_eq!(m.soc.read32(grf::HDPTXPHY0_GRF+0x80).unwrap()&0xe,0xe);
    assert_ne!(m.soc.read32(grf::SYS_GRF+0x384).unwrap()&(1<<16),0,"monitor plugged in");
    // until Linux drives VOP2, the monitor shows the firmware's framebuffer
    assert_eq!(m.soc.shown_size(),Some((1280,720)));
}

#[test]
fn radxa_cm5_device_tree_is_the_module_alone() {
    use emu_core::fdt::Node;
    use rk3588::{boot::{device_tree_for, Hardware}, BoardModel};
    let hw=|board|Hardware{board,cpus:8,sd:true,..Default::default()};
    let parse=|dt:Vec<u8>|Node::parse(&dt).unwrap();
    fn child<'a>(n:&'a Node,name:&str)->Option<&'a Node>{n.children.iter().find(|c|c.name==name)}
    let cm5=parse(device_tree_for(1<<30,"",None,&hw(BoardModel::RadxaCm5)));
    let names:Vec<&str>=cm5.children.iter().map(|c|c.name.as_str()).collect();
    // mainline rk3588s-radxa-cm5.dtsi's compatible; the module's GMAC1 as rgmii-id
    assert_eq!(cm5.prop("compatible").unwrap(),b"radxa,cm5\0rockchip,rk3588s\0");
    let eth=child(&cm5,"ethernet@fe1c0000").expect("the CM5's Ethernet");
    assert_eq!(eth.prop("phy-mode").unwrap(),b"rgmii-id\0");
    assert!(child(&cm5,"serial@feb50000").is_some());
    // cpufreq as on the module: each core's cluster clock through SCMI and the cluster's shared
    // OPP table (mainline's frequencies, 1.8 GHz A55s, 2.4 GHz A76 pairs)
    let cpus=child(&cm5,"cpus").unwrap();
    let cells=|n:&Node,p:&str|n.prop(p).unwrap().chunks(4).map(|c|u32::from_be_bytes(c.try_into().unwrap())).collect::<Vec<u32>>();
    let (c0,c4,c6)=(child(cpus,"cpu@0").unwrap(),child(cpus,"cpu@400").unwrap(),child(cpus,"cpu@600").unwrap());
    assert_eq!(cells(c0,"clocks")[1],rk3588::scmi::clk::CPUL);
    assert_eq!(cells(c4,"clocks")[1],rk3588::scmi::clk::CPUB01);
    assert_eq!(cells(c6,"clocks")[1],rk3588::scmi::clk::CPUB23);
    assert_ne!(cells(c4,"operating-points-v2"),cells(c6,"operating-points-v2"),"one policy per A76 pair");
    let big=child(&cm5,"opp-table-cluster1").unwrap();
    assert!(big.prop("opp-shared").is_some() && child(big,"opp-2400000000").is_some());
    assert!(child(child(&cm5,"opp-table-cluster0").unwrap(),"opp-1800000000").is_some());
    // ethernet0, as mainline's CM5 tree has it (systemd's end0)
    assert_eq!(child(&cm5,"aliases").unwrap().prop("ethernet0").unwrap(),b"/ethernet@fe1c0000\0");
    // none of the Orange Pi 5's other board devices
    for gone in ["usb@fcd00000","analog-sound","hdmi0-sound"] {
        assert!(!names.contains(&gone),"{gone} in the CM5's DT: {names:?}");
    }
    assert!(!names.iter().any(|n|n.starts_with("pcie@")),"{names:?}");
    // the IO board's microSD host, only with a card in the slot (--sd)
    assert!(names.contains(&"mmc@fe2c0000"),"{names:?}");
    let bare=parse(device_tree_for(1<<30,"",None,&Hardware{board:BoardModel::RadxaCm5,cpus:8,sd:false,..Default::default()}));
    assert!(child(&bare,"mmc@fe2c0000").is_none());
    let mcb=parse(device_tree_for(1<<30,"",None,&hw(BoardModel::AsimovMcb)));
    assert_eq!(child(&mcb,"mmc@fe2c0000").unwrap().prop("compatible").unwrap(),b"rockchip,rk3588-dw-mshc\0rockchip,rk3288-dw-mshc\0");
    // the Orange Pi 5 keeps all of them
    let opi5=parse(device_tree_for(1<<30,"",None,&hw(BoardModel::OrangePi5)));
    assert_eq!(opi5.prop("compatible").unwrap(),b"xunlong,orangepi-5\0rockchip,rk3588s\0");
    for kept in ["usb@fcd00000","mmc@fe2c0000","analog-sound"] { assert!(child(&opi5,kept).is_some(),"{kept}"); }
    assert_eq!(child(&opi5,"ethernet@fe1c0000").unwrap().prop("phy-mode").unwrap(),b"rgmii-rxid\0");
}

#[test]
fn radxa_cm5_device_tree_has_the_gpio_banks_and_spi_controllers() {
    use emu_core::fdt::Node;
    use rk3588::{boot::{device_tree_for, Hardware}, spi::{BusDevice, Loopback}, BoardModel};
    fn child<'a>(n:&'a Node,name:&str)->&'a Node{n.children.iter().find(|c|c.name==name).unwrap_or_else(||panic!("no {name}"))}
    let be=|v:&[u8]|v.chunks(4).map(|c|u32::from_be_bytes(c.try_into().unwrap())).collect::<Vec<u32>>();
    let mut hw=Hardware{board:BoardModel::RadxaCm5,cpus:8,..Default::default()};
    hw.spi[0][0]=Some(Loopback.of_node());
    hw.spi[2][1]=Some(Loopback.of_node());
    hw.spi_cs_gpio[2]=[Some((4,7)),None];
    let dt=Node::parse(&device_tree_for(1<<30,"",None,&hw)).unwrap();
    // the banks under the pin controller, on the IOC syscon, numbered by their aliases
    let pinctrl=child(&dt,"pinctrl");
    assert_eq!(pinctrl.prop("compatible").unwrap(),b"rockchip,rk3588-pinctrl\0");
    let ioc=child(&dt,"syscon@fd5f0000");
    assert_eq!(be(pinctrl.prop("rockchip,grf").unwrap()),be(ioc.prop("phandle").unwrap()));
    let aliases=child(&dt,"aliases");
    for (k,base) in ["fd8a0000","fec20000","fec30000","fec40000","fec50000"].into_iter().enumerate() {
        let bank=child(pinctrl,&format!("gpio@{base}"));
        assert_eq!(bank.prop("compatible").unwrap(),b"rockchip,gpio-bank\0");
        assert_eq!(be(bank.prop("interrupts").unwrap()),[0,277+k as u32,4]);
        assert_eq!(be(bank.prop("gpio-ranges").unwrap())[1..],[0,32*k as u32,32]);
        assert_eq!(aliases.prop(&format!("gpio{k}")).unwrap(),format!("/pinctrl/gpio@{base}\0").as_bytes());
    }
    // SPI0, SPI1, SPI4 by alias; the devices at their chip selects; a GPIO chip select
    for (name,base,irq) in [("spi0","feb00000",326),("spi1","feb10000",327),("spi4","fecb0000",330)] {
        let spi=child(&dt,&format!("spi@{base}"));
        assert_eq!(spi.prop("compatible").unwrap(),b"rockchip,rk3588-spi\0rockchip,rk3066-spi\0");
        assert_eq!(be(spi.prop("interrupts").unwrap()),[0,irq,4]);
        assert!(spi.prop("dmas").is_none(),"no DMA: Linux uses the FIFOs");
        assert_eq!(aliases.prop(name).unwrap(),format!("/spi@{base}\0").as_bytes());
    }
    let spi0=child(&dt,"spi@feb00000");
    assert_eq!(child(spi0,"spidev@0").prop("compatible").unwrap(),b"rohm,dh2228fv\0");
    assert!(child(&dt,"spi@feb10000").children.is_empty());
    let spi4=child(&dt,"spi@fecb0000");
    assert_eq!(be(child(spi4,"spidev@1").prop("reg").unwrap()),[1]);
    let gpio4=be(child(pinctrl,"gpio@fec50000").prop("phandle").unwrap())[0];
    assert_eq!(be(spi4.prop("cs-gpios").unwrap()),[gpio4,7,1,0]);
    assert!(spi0.prop("cs-gpios").is_none());
}

#[test]
fn a_gpio_chip_select_selects_its_spi_device_while_low() {
    use rk3588::spi::{BusDevice, OfNode, SpiDevice};
    use std::sync::{Arc, Mutex};
    /// Logs its select changes and the bytes it sees.
    struct Log(Arc<Mutex<Vec<String>>>);
    impl SpiDevice for Log {
        fn select(&mut self,active:bool){self.0.lock().unwrap().push(format!("select {active}"));}
        fn transfer(&mut self,mosi:u8)->u8{self.0.lock().unwrap().push(format!("{mosi:#x}"));mosi^0xff}
    }
    impl emu_core::snap::Snap for Log {
        fn save(&self,_:&mut emu_core::snap::W){}
        fn load(&mut self,_:&mut emu_core::snap::R)->Result<(),emu_core::snap::SnapError>{Ok(())}
    }
    impl BusDevice for Log { fn of_node(&self)->OfNode{OfNode{name:"log",compatible:"test,log",max_hz:1,clock_hz:None}} }
    let log=Arc::new(Mutex::new(Vec::new()));
    let mut m=Machine::new(128<<20).unwrap();
    // SPI4 chip select 0 is GPIO4_A0 (bank 4, pin 0), as `cs-gpios` would make it
    m.soc.spi[2].devices[0]=Some(Box::new(Log(log.clone())));
    m.soc.spi_cs_gpio[2][0]=Some((4,0));
    let (gpio4,spi4)=(0xfec5_0000u64,0xfecb_0000u64);
    // gpiolib: pin 0 an output driving high (inactive), then low
    m.soc.write32(gpio4,0x0001_0001).unwrap();
    m.soc.write32(gpio4+0x08,0x0001_0001).unwrap();
    // the controller: 8-bit frames, enabled; its own SER bit 0 set as spi-rockchip does with a GPIO
    m.soc.write32(spi4,1).unwrap();
    m.soc.write32(spi4+0x0c,1).unwrap();
    m.soc.write32(spi4+0x08,1).unwrap();
    m.soc.write32(spi4+0x400,0x11).unwrap();
    assert_eq!(m.soc.read32(spi4+0x20).unwrap(),0,"the GPIO is high: nothing selected, nothing shifted");
    m.soc.write32(gpio4,0x0001_0000).unwrap();
    assert_eq!(m.soc.read32(spi4+0x800).unwrap(),0xee);
    m.soc.write32(gpio4,0x0001_0001).unwrap();
    assert_eq!(*log.lock().unwrap(),["select true","0x11","select false"]);
}

#[test]
fn asimov_mcb_device_tree_has_six_mcp2518fds_with_gpio_selects_and_interrupts() {
    use emu_core::fdt::Node;
    use rk3588::{asimov_mcb::BUSES, boot::{device_tree_for, Hardware}, BoardModel};
    fn child<'a>(n:&'a Node,name:&str)->&'a Node{n.children.iter().find(|c|c.name==name).unwrap_or_else(||panic!("no {name}"))}
    let be=|v:&[u8]|v.chunks(4).map(|c|u32::from_be_bytes(c.try_into().unwrap())).collect::<Vec<u32>>();
    let mut m=Machine::new(128<<20).unwrap();
    m.board=BoardModel::AsimovMcb;
    m.soc.wire_asimov_mcb();
    let hw=Hardware{cpus:8,..Hardware::of(&m)};
    let dt=Node::parse(&device_tree_for(1<<30,"",None,&hw)).unwrap();
    assert_eq!(dt.prop("compatible").unwrap(),b"radxa,cm5\0rockchip,rk3588s\0","the carrier is an overlay: the module's compatible");
    assert!(std::str::from_utf8(dt.prop("model").unwrap()).unwrap().starts_with("Asimov 1 motion control board"));
    let clock=child(&dt,"can-clock");
    assert_eq!(be(clock.prop("clock-frequency").unwrap()),[40_000_000]);
    let clock=be(clock.prop("phandle").unwrap())[0];
    let pinctrl=child(&dt,"pinctrl");
    let bank=|k:usize|be(child(pinctrl,["gpio@fd8a0000","gpio@fec20000","gpio@fec30000","gpio@fec40000","gpio@fec50000"][k]).prop("phandle").unwrap())[0];
    let spis=["spi@feb00000","spi@feb10000","spi@fecb0000"];
    for b in BUSES {
        let spi=child(&dt,spis[b.spi]);
        let can=child(spi,&format!("can@{}",b.cs));
        assert_eq!(can.prop("compatible").unwrap(),b"microchip,mcp2518fd\0","{}",b.name);
        assert_eq!(be(can.prop("spi-max-frequency").unwrap()),[20_000_000]);
        assert_eq!(be(can.prop("clocks").unwrap()),[clock]);
        assert_eq!(be(can.prop("interrupt-parent").unwrap()),[bank(b.int_gpio.0)],"{}",b.name);
        assert_eq!(be(can.prop("interrupts").unwrap()),[b.int_gpio.1,2],"{}: falling edge",b.name);
        let cs=be(spi.prop("cs-gpios").unwrap());
        assert_eq!(cs[3*b.cs..3*b.cs+3],[bank(b.cs_gpio.0),b.cs_gpio.1,1],"{}: active-low GPIO select",b.name);
    }
}

#[test]
fn asimov_mcb_has_i2c7_as_bus_7_with_its_imu_and_no_device_node() {
    use emu_core::fdt::Node;
    use rk3588::{boot::{device_tree_for, Hardware}, BoardModel};
    let be=|v:&[u8]|v.chunks(4).map(|c|u32::from_be_bytes(c.try_into().unwrap())).collect::<Vec<u32>>();
    let dt_of=|board:BoardModel|{
        let mut m=Machine::new(128<<20).unwrap();
        m.board=board;
        if board==BoardModel::AsimovMcb {m.soc.wire_asimov_mcb();}
        let hw=Hardware{cpus:8,..Hardware::of(&m)};
        Node::parse(&device_tree_for(1<<30,"",None,&hw)).unwrap()
    };
    let dt=dt_of(BoardModel::AsimovMcb);
    let i2c=dt.children.iter().find(|c|c.name=="i2c@fec90000").expect("I2C7");
    assert_eq!(i2c.prop("compatible").unwrap(),b"rockchip,rk3588-i2c\0rockchip,rk3399-i2c\0");
    assert_eq!(be(i2c.prop("interrupts").unwrap()),[0,324,4]);
    assert!(i2c.children.is_empty(),"mcb-io.dts enables I2C7 without a device: software uses /dev/i2c-7");
    let aliases=dt.children.iter().find(|c|c.name=="aliases").unwrap();
    assert_eq!(aliases.prop("i2c7").unwrap(),b"/i2c@fec90000\0");
    let cm5=dt_of(BoardModel::RadxaCm5);
    assert!(!cm5.children.iter().any(|c|c.name=="i2c@fec90000"),"a bare CM5 has no I2C7 node");
    // the IMU takes a sample; without the board's wiring there is none
    let mut m=Machine::new(128<<20).unwrap();
    assert!(!m.soc.imu_sample(0,[0.0;3],[0.0;3],25.0));
    m.soc.wire_asimov_mcb();
    assert!(m.soc.imu_sample(1_000_000,[0.5,0.0,0.0],[0.0,0.0,9.81],25.0));
    assert_eq!(m.soc.imu().unwrap().gyro,[0.5,0.0,0.0]);
}

#[test]
fn an_mcp2518fd_interrupt_pulls_its_gpio_low_and_raises_the_bank_interrupt() {
    use peripherals::mcp2518fd::CanFrame;
    use rk3588::asimov_mcb::{bus, BUSES};
    let mut m=Machine::new(128<<20).unwrap();
    m.soc.wire_asimov_mcb();
    let k=bus("can_left_leg").unwrap();
    assert_eq!(bus("spi0.1"),Some(k));
    let (b,pin)=BUSES[k].int_gpio;
    let gpio=[0xfd8a_0000u64,0xfec2_0000,0xfec3_0000,0xfec4_0000,0xfec5_0000][b];
    m.soc.device_lines();
    assert_eq!(m.soc.read32(gpio+0x70).unwrap()>>pin&1,1,"idle: the INT line is high");
    // gpiolib: the pin a falling-edge interrupt
    let bit=1u32<<(pin%16);
    let hi=if pin>=16 {4} else {0};
    m.soc.write32(gpio+0x20+hi,bit<<16|bit).unwrap();
    m.soc.write32(gpio+0x28+hi,bit<<16).unwrap();
    m.soc.write32(gpio+0x10+hi,bit<<16|bit).unwrap();
    // the chip in Configuration mode takes no frame; enabled and listening, it does
    assert!(!m.soc.can_receive(k,&CanFrame::new(1,false,&[])));
    {
        // the driver's setup, straight into the chip: RX FIFO 1 behind filter 0, RXIE; CAN 2.0 mode
        use rk3588::spi::SpiDevice;
        let (spi,cs)=(BUSES[k].spi,BUSES[k].cs);
        let chip=m.soc.spi[spi].devices[cs].as_mut().unwrap();
        let mut write=|addr:u16,v:u32|{
            chip.select(true);
            for x in (0x2000|addr).to_be_bytes().into_iter().chain(v.to_le_bytes()) { chip.transfer(x); }
            chip.select(false);
        };
        write(0x50+0xc,3<<24|1);
        write(0x1d0,0x81);
        write(0x1c,1<<17);
        write(0x00,6<<24);
    }
    assert!(m.soc.can_receive(k,&CanFrame::new(0x006,false,&[0xbb])));
    m.soc.device_lines();
    assert_eq!(m.soc.read32(gpio+0x70).unwrap()>>pin&1,0,"INT asserted: the line is low");
    assert_ne!(m.soc.read32(gpio+0x50).unwrap()&(1<<pin),0,"the falling edge latched");
}
