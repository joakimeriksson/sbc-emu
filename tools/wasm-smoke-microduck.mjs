// Headless check of Pollen Robotics' Microduck in the browser build: boots web/wasm/sbc-emu.wasm
// the way the page does (Pollen's microduck_yocto eMMC image, RAUC slot A, read a few sectors at a
// time through sbc_disk_read), with a random identity, and times the boot on the debug shell
// (ttyS3): the kernel, systemd's debug shell, `systemctl is-system-running --wait`, and robotd.
//   node tools/wasm-smoke-microduck.mjs [seconds] [image]
// (image: cache/microduck/microduck-image-microduck-face-board-v1.rootfs-*.wic)
// SBC_JIT=0 turns the JIT off, SBC_WASM picks another build, SBC_RAM_MB the guest's RAM (1024),
// SBC_PROGRESS=1 reports every 10 s. SBC_BUS=1 puts a world on the servo bus that answers
// nothing (only its clock: the no-catch-up pacing), to time that path; SBC_ECHO=0 hides the console.
import fs from 'node:fs';
import crypto from 'node:crypto';

let ex, jitFree = [], jitUsed = new Set();
function jitCompile(ptr, len) {
  ptr >>>= 0;
  const t = ex.__indirect_function_table;
  const mod = new WebAssembly.Module(new Uint8Array(ex.memory.buffer).slice(ptr, ptr + len));
  const inst = new WebAssembly.Instance(mod, { env: { memory: ex.memory, table: t } });
  const idx = jitFree.length ? jitFree.pop() : t.grow(1);
  t.set(idx, inst.exports.f); jitUsed.add(idx); return idx;
}
function jitReset() { const t = ex.__indirect_function_table; for (const i of jitUsed) { t.set(i, null); jitFree.push(i); } jitUsed.clear(); }

const secs = Number(process.argv[2] || 1800);
const image = process.argv[3] || fs.readdirSync('cache/microduck').filter((f) => f.endsWith('.wic')).map((f) => `cache/microduck/${f}`)[0];
if (!image) throw new Error('no .wic in cache/microduck: give the image');
const fd = fs.openSync(image, 'r');
const size = fs.fstatSync(fd).size;
let diskReads = 0, diskBytes = 0;
function diskRead(lba, count, out) {
  out >>>= 0;
  const buf = new Uint8Array(ex.memory.buffer, out, count * 512);
  const n = fs.readSync(fd, buf, 0, count * 512, lba * 512);
  if (n < count * 512) buf.fill(0, n);
  diskReads++; diskBytes += count * 512;
}
let exchanges = 0;
function busExchange(t, out, len, ans, cap) {
  exchanges++;
  new DataView(ex.memory.buffer).setUint32(ans >>> 0, 0, true);   // no answer: an empty bus
  return 0;
}
const { instance } = await WebAssembly.instantiate(fs.readFileSync(process.env.SBC_WASM ?? 'target/wasm32-unknown-unknown/wasm/sbc_emu_wasm.wasm'),
  { env: { sbc_disk_read: diskRead, sbc_jit_compile: jitCompile, sbc_jit_reset: jitReset, sbc_host_now_ms: () => performance.now(), sbc_bus_exchange: busExchange } });
ex = instance.exports;
const mem = () => new Uint8Array(ex.memory.buffer);
const put = (bytes) => { const p = ex.sbc_alloc(bytes.length) >>> 0; mem().set(bytes, p); return [p, bytes.length]; };
// a new duck: random chip id and key, a label of Pollen's SKU shape (duck_board::Identity)
const hex = (n) => crypto.randomBytes(n).toString('hex');
const id = `otp-id ${hex(16)}\nlabel 9990000012651${String(1 + crypto.randomInt(99999)).padStart(5, '0')}\nkey ${hex(32)}\n`;
const append = 'systemd.debug_shell=ttyS3 systemd.mask=serial-getty@ttyS3.service';
const [ip, il] = put(Buffer.from(id)), [ap, al] = put(Buffer.from(append));
const flags = (process.env.SBC_BUS === '1' ? 1 : 0) | 2 | 4 | 8;   // bus?, USB-C PC, Wi-Fi, speaker
const rc = ex.sbc_boot_microduck(Number(process.env.SBC_RAM_MB ?? 1024), size / 512, Date.now() / 1000, flags, ip, il, ap, al);
if (rc !== 0) throw new Error(`boot setup failed: ${rc}`);
console.log('board', ex.sbc_board(), '· jit', process.env.SBC_JIT === '0' ? (ex.sbc_jit(0), 'off') : (ex.sbc_jit(1) ? 'on' : 'unavailable'), '·', image, `(${(size / 1e9).toFixed(2)} GB)`);

const t0 = performance.now(), wall = () => (performance.now() - t0) * 1e6;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// [what to wait for on the console, what to type then]
const steps = [
  ['Booting Linux', null],
  ['systemd', null],
  ['sh-5.3#', 'export SYSTEMD_COLORS=0 SYSTEMD_PAGER= PAGER=cat; systemctl is-system-running --wait; echo BOOT_$((40+2))\r'],
  ['BOOT_42', 'systemctl is-active robotd mediad btd configd NetworkManager | tr "\\n" " "; echo; robotctl health 2>&1 | head -5; echo DONE_$((40+2))\r'],
  ['DONE_42', null],
];
const echo = process.env.SBC_ECHO !== '0';
let uart = '', seen = 0, step = 0, pending = [], lastProgress = 0;
const marks = [];
const mark = (what) => marks.push(`${what}: ${((performance.now() - t0) / 1000).toFixed(1)} s wall, ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns, guest ${(ex.sbc_now_ns() / 1e9).toFixed(2)} s`);
while (performance.now() - t0 < secs * 1000 && step < steps.length) {
  while (pending.length && ex.sbc_uart_room()) ex.sbc_uart_in(pending.shift());
  const r = ex.sbc_run(2_000_000, wall());
  const n = ex.sbc_uart_take();
  if (n) { const s = new TextDecoder().decode(mem().slice(ex.sbc_uart_ptr() >>> 0, (ex.sbc_uart_ptr() >>> 0) + n)); uart += s; if (echo) process.stdout.write(s); }
  ex.sbc_audio_take();
  const [want, send] = steps[step];
  const at = uart.indexOf(want, seen);
  if (at >= 0) {
    seen = at + want.length;
    mark(want);
    if (send) pending.push(...Buffer.from(send));
    step++;
  }
  if (process.env.SBC_PROGRESS && performance.now() - lastProgress > 10000) {
    lastProgress = performance.now();
    const el = (lastProgress - t0) / 1000;
    console.error(`[${el.toFixed(0)} s] ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns (${(ex.sbc_insns() / el / 1e6).toFixed(0)} MIPS), guest ${(ex.sbc_now_ns() / 1e9).toFixed(1)} s, ${ex.sbc_jit_blocks()} blocks, disk ${diskReads} reads ${(diskBytes / 1e6).toFixed(0)} MB, bus ${exchanges}`);
  }
  if (r === 2) { console.log('\nstopped', ex.sbc_stop_kind(), ex.sbc_stop_pc().toString(16), (ex.sbc_stop_insn() >>> 0).toString(16)); break; }
  if (r === 1) { await sleep(Math.min(ex.sbc_wait_ms(), 5)); ex.sbc_wake(wall()); }
}
const el = (performance.now() - t0) / 1000;
const rl = ex.sbc_duck_report(), report = new TextDecoder().decode(mem().slice(ex.sbc_duck_report_ptr() >>> 0, (ex.sbc_duck_report_ptr() >>> 0) + rl));
console.log(`\n--- ${step === steps.length ? 'PASS' : 'INCOMPLETE'}: wall ${el.toFixed(1)} s, ${(ex.sbc_insns() / 1e9).toFixed(2)} G insns (${(ex.sbc_insns() / el / 1e6).toFixed(0)} MIPS), guest ${(ex.sbc_now_ns() / 1e9).toFixed(1)} s, ${ex.sbc_jit_blocks()} blocks compiled; disk ${diskReads} reads, ${(diskBytes / 1e6).toFixed(0)} MB`);
for (const m of marks) console.log('  ' + m);
if (report) console.log(report);
process.exit(step === steps.length ? 0 : 1);
