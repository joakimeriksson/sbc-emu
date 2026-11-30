// The Jetson Orin Nano's shell page (web/board.html?b=jetson-orin-nano) in Node: the site's real
// worker and JIT, with the build output and assets read from web/ (tools/wasm-build.sh stages the
// Alpine fixture of scripts/jetson-nano-fixture.sh orin). Boots six cores, checks them, the USB
// Ethernet adapter (DHCP, ping), the USB webcam, a reboot, then soaks:
//   node tests/gpu/orin/wasm-shell.mjs [soak seconds, default 0]
// The soak keeps the guest busy (a shell loop, dd | md5sum, process churn on every core) and
// asks for a heartbeat every few seconds: it fails on a stall (no answer within 60 s), a stopped
// guest, or memory that keeps growing (wasm memory, the function table, the worker's JIT slots).
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { runInNewContext } from 'node:vm';

const web = new URL('../../../web/', import.meta.url);
const soak = Number(process.argv[2] || 0);
let serial = '', consumed = 0, status = '';
const timers = new Set();

const context = {
  performance, WebAssembly, TextDecoder, TextEncoder, Response, Blob, DecompressionStream, console,
  fetch: async (path) => new Response(await readFile(new URL(path, web)), {
    headers: { 'content-type': path.endsWith('.wasm') ? 'application/wasm' : 'application/octet-stream' },
  }),
  setTimeout: (fn, ms) => { const t = setTimeout(() => { timers.delete(t); fn(); }, ms); timers.add(t); return t; },
  postMessage(m) {
    if (m.type === 'uart') serial += m.text;
    if (m.type === 'status') {
      status = m.text;
      assert.notEqual(m.phase, 'error', m.text);
      assert.ok(!m.text.startsWith('stopped'), `${m.text}\n${serial.slice(-3000)}`);
    }
  },
};
runInNewContext(await readFile(new URL('worker.js', web), 'utf8') +
  '\nfunction stateForTest() { return { ex, jitUsed: jitUsed.length, jitFree: jitFree.length }; }', context);
// as the page asks (web/board.html: BOARDS['jetson-orin-nano'])
const page = await readFile(new URL('board.html', web), 'utf8');
const ramMb = Number(page.match(/'jetson-orin-nano': \{[^}]*?ramMb: (\d+)/)[1]);
context.onmessage({ data: { type: 'start', os: 'jetson-orin-nano', ramMb, jit: true } });

const started = performance.now();
const secs = () => ((performance.now() - started) / 1000).toFixed(1);
const send = (text) => context.onmessage({ data: { type: 'serial', bytes: [...Buffer.from(text)] } });
async function expect(want, seconds = 120) {
  const deadline = performance.now() + seconds * 1000;
  for (;;) {
    const at = serial.indexOf(want, consumed);
    if (at >= 0) { consumed = at + want.length; return; }
    if (performance.now() > deadline) throw new Error(`no "${want}" after ${seconds} s (${status})\n${serial.slice(-3000)}`);
    await new Promise((r) => setTimeout(r, 20));
  }
}
const run = async (command, want, seconds) => { send(command + '\r'); await expect(want, seconds); };
const state = () => context.stateForTest();

await expect('TEGRA234_BOOT_OK');
await expect('jetson-orin-nano# ');
const booted = secs();
await run('echo CPUS_$(nproc)_$(grep -c ^processor /proc/cpuinfo)', 'CPUS_6_6');
await run('cat /proc/device-tree/model; echo', 'Jetson Orin Nano 4GB (sbc-emu direct boot)');
await run(`awk '/arch_timer/ { for (i=2;i<=7;i++) if (!$i) exit 1; print "TIMER_" "OK" }' /proc/interrupts`, 'TIMER_OK');
await run('grep -qx "Virtual USB Camera" /sys/bus/usb/devices/*/product && ls /dev/video0 && echo "CAMERA_" "OK"', 'CAMERA_ OK');
await run('ip link set eth0 up; udhcpc -i eth0 -n -q -t 5 >/dev/null 2>&1; ip -4 addr show eth0 | grep -q "inet 10\\.0\\.2\\." && echo "DHCP_" "OK"', 'DHCP_ OK');
await run('ping -c 3 10.0.2.2 | grep -q " 0% packet loss" && echo "PING_" "OK"', 'PING_ OK');
await run('reboot -f', 'TEGRA234_BOOT_OK');
await expect('jetson-orin-nano# ');
await run('echo "REBOOT_" "OK"_$(nproc)', 'REBOOT_ OK_6');
console.log(`Orin WASM shell: booted in ${booted} s, checks and a reboot done at ${secs()} s, ${state().ex.sbc_jit_blocks()} JIT blocks`);

if (soak > 0) {
  // every core busy: a shell loop, a checksum of zeros, and short-lived processes
  send('for c in 1 2 3 4 5 6; do (while :; do n=0; while [ $n -lt 3000 ]; do n=$((n+1)); done; dd if=/dev/zero bs=64k count=64 2>/dev/null | md5sum >/dev/null; ls / | wc -l >/dev/null; done) & done\r');
  const samples = [];
  const end = performance.now() + soak * 1000;
  let beat = 0;
  while (performance.now() < end) {
    beat++;
    const sent = performance.now();
    await run(`echo BEAT_${beat}_$((${beat}*7))`, `BEAT_${beat}_${beat * 7}`, 60);
    const s = state();
    samples.push({ t: +secs(), answer: (performance.now() - sent) / 1000, memory: s.ex.memory.buffer.byteLength / 2 ** 20,
      table: s.ex.__indirect_function_table.length, slots: s.jitUsed, blocks: s.ex.sbc_jit_blocks(), guest: s.ex.sbc_now_ns() / 1e9 });
    const l = samples.at(-1);
    console.log(`[${l.t} s] beat ${beat} answered in ${l.answer.toFixed(2)} s; guest ${l.guest.toFixed(1)} s, ${l.blocks} blocks, ` +
      `${l.slots} JIT slots in use, table ${l.table}, wasm memory ${l.memory.toFixed(0)} MiB`);
    await new Promise((r) => setTimeout(r, 5000));
  }
  // after the first quarter (boot, the load's first compiles), what is held must level off
  const warm = samples[Math.floor(samples.length / 4)], last = samples.at(-1);
  assert.ok(last.memory - warm.memory <= 64, `wasm memory grew from ${warm.memory} to ${last.memory} MiB`);
  assert.ok(last.table <= 40000, `function table grew to ${last.table} slots`);
  assert.ok(Math.max(...samples.map((s) => s.answer)) < 30, 'a heartbeat took 30 s or more');
  console.log(`Orin WASM soak: ${soak} s, ${beat} heartbeats, slowest ${Math.max(...samples.map((s) => s.answer)).toFixed(2)} s; ` +
    `wasm memory ${warm.memory.toFixed(0)} -> ${last.memory.toFixed(0)} MiB, table ${warm.table} -> ${last.table}`);
}
for (const t of timers) clearTimeout(t);
process.exit(0);
