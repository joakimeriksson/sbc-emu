// Headless check of the Orange Pi RV in the browser build: boots web/wasm/sbc-emu.wasm the way
// web/worker.js does (OpenSBI fw_dynamic, Alpine's mainline Image, the stock DTB and the BusyBox
// initramfs of scripts/orangepi-rv-fixture.sh), waits for the shell on the serial console, runs
// a few commands on all four harts and reports the times.
//   node tools/wasm-smoke-opirv.mjs [seconds] [dir]     (dir: cache/orangepi-rv)
// SBC_BOARD=visionfive2 boots the VisionFive 2 instead (sbc_boot_vf2, dir cache/visionfive2 from
// scripts/visionfive2-fixture.sh, its own device tree) with the page's initramfs (whose prompt
// names the board: cache/orangepi-rv/web/initramfs.cpio.gz) and checks its model and both
// Ethernet ports.
// SBC_JIT=0 turns the JIT off, SBC_JIT_HOT=n sets the compile threshold, SBC_WASM picks another
// build, SBC_INITRD another initramfs (the demo's: cache/orangepi-rv/web/initramfs.cpio.gz),
// SBC_PROGRESS=1 reports every 10 s.
import fs from 'node:fs';

let ex, jitFree = [], jitUsed = new Set();
function jitCompile(ptr, len) {
  const t = ex.__indirect_function_table;
  const mod = new WebAssembly.Module(new Uint8Array(ex.memory.buffer).slice(ptr, ptr + len));
  const inst = new WebAssembly.Instance(mod, { env: { memory: ex.memory, table: t } });
  const idx = jitFree.length ? jitFree.pop() : t.grow(1);
  t.set(idx, inst.exports.f); jitUsed.add(idx); return idx;
}
function jitReset() { const t = ex.__indirect_function_table; for (const i of jitUsed) { t.set(i, null); jitFree.push(i); } jitUsed.clear(); }

const vf2 = process.env.SBC_BOARD === 'visionfive2';
const secs = Number(process.argv[2] || 600), dir = process.argv[3] || (vf2 ? 'cache/visionfive2' : 'cache/orangepi-rv');
const dtbName = vf2 ? 'jh7110-starfive-visionfive-2-v1.3b.dtb' : 'jh7110-orangepi-rv.dtb', prompt = vf2 ? 'visionfive2#' : 'orangepi-rv#';
const { instance } = await WebAssembly.instantiate(fs.readFileSync(process.env.SBC_WASM ?? 'web/wasm/sbc-emu.wasm'),
  { env: { sbc_disk_read: () => {}, sbc_jit_compile: jitCompile, sbc_jit_reset: jitReset, sbc_host_now_ms: () => performance.now() } });
ex = instance.exports;
const mem = () => new Uint8Array(ex.memory.buffer);
const load = (f) => { const b = fs.readFileSync(f); const p = ex.sbc_alloc(b.length); mem().set(b, p); return [p, b.length]; };
const [fp, fl] = load(`${dir}/fw_dynamic.bin`), [kp, kl] = load(`${dir}/Image`), [dp, dl] = load(`${dir}/${dtbName}`), [ip, il] = load(process.env.SBC_INITRD ?? (vf2 ? 'cache/orangepi-rv/web/initramfs.cpio.gz' : `${dir}/initramfs.cpio.gz`));
if ((vf2 ? ex.sbc_boot_vf2 : ex.sbc_boot_opirv)(1024, fp, fl, kp, kl, dp, dl, ip, il, 0, 0) !== 0) throw new Error('boot setup failed');
console.log('board', ex.sbc_board(), 'jit', process.env.SBC_JIT === '0' ? (ex.sbc_jit(0), 'off') : (ex.sbc_jit(1) ? 'on' : 'unavailable'));
if (process.env.SBC_JIT_HOT) ex.sbc_jit_hot(Number(process.env.SBC_JIT_HOT));

const t0 = performance.now(), wall = () => (performance.now() - t0) * 1e6;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const steps = [
  ...(vf2 ? [[prompt, "tr -d '\\0' < /proc/device-tree/model; echo; ls /sys/class/net | tr '\\n' ' '; echo\r"],
             ['StarFive VisionFive 2 v1.3B', null], ['eth0 eth1 lo', null]] : []),
  [prompt, 'uname -m; grep -c ^processor /proc/cpuinfo\r'],
  [prompt, "awk 'BEGIN { x = atan2(1,1)*4; print \"fp\", x, sqrt(2) }'\r"],
  ['fp 3.14159 1.41421', 'for i in 1 2 3 4; do (n=0; while [ $n -lt 20000 ]; do n=$((n+1)); done; echo done$i) & done; wait; echo PAR_$((40+2))\r'],
  ['PAR_42', null],
];
let uart = '', seen = 0, step = 0, pending = [], lastProgress = 0;
const marks = [];
while (performance.now() - t0 < secs * 1000 && step < steps.length) {
  while (pending.length && ex.sbc_uart_room()) ex.sbc_uart_in(pending.shift());
  const r = ex.sbc_run(2_000_000, wall());
  const n = ex.sbc_uart_take();
  if (n) { const s = new TextDecoder().decode(mem().slice(ex.sbc_uart_ptr(), ex.sbc_uart_ptr() + n)); uart += s; process.stdout.write(s); }
  let at;
  while (step < steps.length && (at = uart.indexOf(steps[step][0], seen)) >= 0) {
    const [want, send] = steps[step];
    seen = at + want.length;
    marks.push(`${want}: ${((performance.now() - t0) / 1000).toFixed(1)} s wall, ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns, guest ${(ex.sbc_now_ns() / 1e9).toFixed(2)} s`);
    step++;
    if (send) { pending.push(...Buffer.from(send)); break; }
  }
  if (process.env.SBC_PROGRESS && performance.now() - lastProgress > 10000) {
    lastProgress = performance.now();
    console.error(`[${((lastProgress - t0) / 1000).toFixed(0)} s] ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns, guest ${(ex.sbc_now_ns() / 1e9).toFixed(1)} s, pc ${ex.sbc_stop_pc().toString(16)}, ${ex.sbc_jit_blocks()} blocks`);
  }
  if (r === 2) { console.log('\nstopped', ex.sbc_stop_kind(), ex.sbc_stop_pc().toString(16), (ex.sbc_stop_insn() >>> 0).toString(16)); break; }
  if (r === 1) { await sleep(Math.min(ex.sbc_wait_ms(), 5)); ex.sbc_wake(wall()); }
}
const el = (performance.now() - t0) / 1000;
console.log(`\n--- ${step === steps.length ? 'PASS' : 'INCOMPLETE'}: wall ${el.toFixed(1)} s, ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns (${(ex.sbc_insns() / el / 1e6).toFixed(0)} MIPS), ${ex.sbc_jit_blocks()} blocks compiled`);
for (const m of marks) console.log('  ' + m);
process.exit(step === steps.length ? 0 : 1);
