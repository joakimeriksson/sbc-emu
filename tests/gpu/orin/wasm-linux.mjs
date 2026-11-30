// Boot a Linux Image on the Jetson Orin Nano in the WebAssembly build (web/wasm/sbc-emu.wasm, with
// the site worker's JIT glue) and drive its serial console with a native test script
// (`serial`, `wait-serial`, `quit`, comments).
//   node tests/gpu/orin/wasm-linux.mjs IMAGE INITRD SCRIPT [ioctl|cuda|egl|script]
// The kind checks the console output as tests/gpu/run-orin-*.sh do natively; `script` only needs
// the script to finish. The machine (as the CLI's options), from the environment:
//   SBC_ORIN_GPU=on|qt|off   the GPU (default on: the silicon path; qt: NVIDIA's QT platform)
//   SBC_ORIN_CORES=N         cores, 1..6 (default 1), taking turns on this thread
//   SBC_ORIN_RAM_MB=N        guest RAM (default 768)
//   SBC_ORIN_DEVICES=...     comma-separated: bpmp, tegra-uart, usb-net, camera, usb-audio,
//                            drive=IMAGE (a USB stick; writes stay in memory)
//   SBC_ORIN_APPEND=...      the kernel command line (default: the board's)
//   SBC_ORIN_JIT=off         the CPU JIT turned on, then off (`sbc_jit(0)`): no block may be
//                            compiled, also after a reboot (default on)
//   SBC_WASM_TIMEOUT=S       host seconds for the whole script (default 120)
//   SBC_WASM_LOG=FILE        the console output, written as it arrives
import assert from 'node:assert/strict';
import { closeSync, openSync, readSync, statSync, writeSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { runInNewContext } from 'node:vm';

const flags = { bpmp: 4, 'tegra-uart': 16, 'usb-net': 32, camera: 64, 'usb-audio': 128 };
let drive = null, driveSectors = 0;
let deviceFlags = 0;
for (const d of (process.env.SBC_ORIN_DEVICES || '').split(',').filter(Boolean)) {
  if (d.startsWith('drive=')) {
    drive = openSync(d.slice(6), 'r');
    driveSectors = statSync(d.slice(6)).size / 512;
    deviceFlags |= 256;
  } else {
    assert.ok(d in flags, `unknown device ${d} (expected ${Object.keys(flags).join(', ')}, drive=IMAGE)`);
    deviceFlags |= flags[d];
  }
}
const gpu = process.env.SBC_ORIN_GPU || 'on';
deviceFlags |= { on: 1, qt: 2, off: 0 }[gpu] ?? assert.fail(`SBC_ORIN_GPU=${gpu}: expected on, qt or off`);

const context = { WebAssembly, TextDecoder, performance, console };
const worker = await readFile('web/worker.js', 'utf8');
runInNewContext(worker + '\nfunction setExports(exports) { ex = exports; }', context);
const { instance } = await WebAssembly.instantiate(await readFile(process.env.SBC_WASM ?? 'web/wasm/sbc-emu.wasm'), {
  env: {
    sbc_jit_compile: context.jitCompile,
    sbc_jit_reset: context.jitReset,
    sbc_host_now_ms: () => performance.now(),
    sbc_disk_read: (lba, count, ptr) => {
      assert.ok(drive !== null, 'unexpected disk read');
      const out = memory().subarray(ptr >>> 0, (ptr >>> 0) + count * 512);
      out.fill(0);
      readSync(drive, out, 0, out.length, lba * 512);
    },
  },
});
const ex = instance.exports;
context.setExports(ex);

const memory = () => new Uint8Array(ex.memory.buffer);
async function load(data) {
  const ptr = ex.sbc_alloc(data.length) >>> 0;
  memory().set(data, ptr);
  return [ptr, data.length];
}

const [kernel, initrd, script, kind = 'ioctl'] = process.argv.slice(2);
const append = process.env.SBC_ORIN_APPEND ? Buffer.from(process.env.SBC_ORIN_APPEND) : Buffer.alloc(0);
const cores = Number(process.env.SBC_ORIN_CORES || 1), ramMb = Number(process.env.SBC_ORIN_RAM_MB || 768);
assert.equal(ex.sbc_boot_orin_with(ramMb, cores, deviceFlags, driveSectors, ...await load(await readFile(kernel)),
  ...await load(initrd ? await readFile(initrd) : Buffer.alloc(0)), ...await load(append)), 0, 'boot setup failed');
assert.equal(ex.sbc_jit(1), 1, 'AArch64 JIT unavailable');
const jit = process.env.SBC_ORIN_JIT !== 'off';
if (!jit) assert.equal(ex.sbc_jit(0), 0, 'the JIT stays on');

const log = process.env.SBC_WASM_LOG ? openSync(process.env.SBC_WASM_LOG, 'w') : null;
let serial = '';
let consumed = 0;
const out = new TextDecoder();
const pending = [];
const started = performance.now();
const deadline = started + Number(process.env.SBC_WASM_TIMEOUT || 120) * 1000;
// the most instructions one sbc_run call ran (a reboot starts the count again), and its time
const budget = 2_000_000;
let most = 0, mostMs = 0;
for (const line of (await readFile(script, 'utf8')).trim().split('\n')) {
  if (line === 'quit') break;
  if (line.startsWith('#') || !line.trim()) continue;
  if (line.startsWith('serial ')) {
    pending.push(...Buffer.from(line.slice(7).replace(/\\r/g, '\r')));
    continue;
  }
  assert.ok(line.startsWith('wait-serial '), `unrecognized command: ${line}`);
  const expected = line.slice(12);
  let found;
  while ((found = serial.indexOf(expected, consumed)) === -1) {
    if (performance.now() > deadline) throw new Error(`Timed out waiting for ${expected}\n${serial.slice(-4000)}`);
    while (pending.length && ex.sbc_uart_room()) ex.sbc_uart_in(pending.shift());
    const before = ex.sbc_insns(), t = performance.now();
    const state = ex.sbc_run(budget, ex.sbc_now_ns() + 20e6);
    const after = ex.sbc_insns(), ran = after >= before ? after - before : after;
    most = Math.max(most, ran);
    mostMs = Math.max(mostMs, performance.now() - t);
    // (the cores take turns in rounds: a call may end a little past its budget, never far)
    assert.ok(ran <= 4 * budget, `one sbc_run(${budget}) ran ${ran} instructions in ${(performance.now() - t).toFixed(0)} ms`);
    assert.notEqual(state, 2, `guest stopped at 0x${ex.sbc_stop_pc().toString(16)}\n${serial.slice(-4000)}`);
    const size = ex.sbc_uart_take();
    if (size) {
      const ptr = ex.sbc_uart_ptr() >>> 0;
      const text = out.decode(memory().subarray(ptr, ptr + size));
      serial += text;
      if (log !== null) writeSync(log, text);
    }
  }
  consumed = found + expected.length;
}
if (log !== null) closeSync(log);
if (drive !== null) closeSync(drive);
if (jit) assert.ok(ex.sbc_jit_blocks() > 0);
// (an empty sum of f64 is -0)
else assert.ok(ex.sbc_jit_blocks() === 0, `the JIT compiled ${ex.sbc_jit_blocks()} blocks after sbc_jit(0)`);
// every line the native test checks (one alternation would pass on any single one)
const lines = (...wanted) => {
  for (const want of wanted) assert.match(serial, new RegExp(`^${want}[ \\t\\r]*$`, 'm'), `missing: ${want}\n${serial.slice(-4000)}`);
};
if (kind === 'cuda') {
  lines('cuInit=0', 'CUDA device: Orin', 'CUDA compute capability: 8\\.7', 'cuCtxCreate=0', 'cuMemAlloc=0', 'cuMemcpyHtoD=0',
    'cuMemcpyDtoH=0 data=0xfeedcafe', 'cuLaunchKernel=0', 'cuCtxSynchronize=0', 'CUDA kernel output=0x24681357 status=0',
    'CUDA_PROBE_ STATUS=0', 'CUDA_VADD_ STATUS=0');
  console.log('Orin WASM Linux GPU: CUDA kernel output=0x24681357 status=0, vector add passed');
} else if (kind === 'egl') {
  lines('EGL_PROBE_ STATUS=0', 'TRIANGLE_PROBE_ STATUS=0', 'GL pixel: 255 0 0 255');
  console.log('Orin WASM Linux GPU: GL pixel: 255 0 0 255');
} else if (kind === 'ioctl') {
  lines('NVGPU_IOCTL_ STATUS=0');
  const irq = serial.match(/^\s*\d+:\s+[1-9]\d*\s+GICv3 48[0-7] Level\s+host1x_syncpt/m);
  assert.ok(irq, serial.slice(-4000));
  console.log('Orin WASM Linux GPU: NVGPU_IOCTL_ STATUS=0');
  console.log(irq[0].trim());
} else {
  assert.equal(kind, 'script', `unknown kind ${kind}`);
}
const table = ex.__indirect_function_table.length;
console.log(`Orin WASM: ${cores} core(s), ${((performance.now() - started) / 1000).toFixed(1)} s host, ` +
  `${(ex.sbc_now_ns() / 1e9).toFixed(1)} s guest, ${ex.sbc_jit_blocks()} JIT blocks${jit ? '' : ' (JIT off)'}, ${table} table slots, ` +
  `${(ex.memory.buffer.byteLength / 2 ** 20).toFixed(0)} MiB wasm memory; longest call ${most} instructions, ${mostMs.toFixed(0)} ms`);
