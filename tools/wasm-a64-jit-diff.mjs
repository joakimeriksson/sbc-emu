// The A64 WebAssembly JIT against the interpreter on random programs (wasm/src/a64_diff.rs).
//   node tools/wasm-a64-jit-diff.mjs [cases] [seed]      (SBC_WASM: another build)
import fs from 'node:fs';
import { fusedMultiplyAdd } from './wasm-relaxed-simd.mjs';
const [cases, seed] = [Number(process.argv[2] ?? 4000), Number(process.argv[3] ?? 1)];
const mod = new WebAssembly.Module(fs.readFileSync(process.env.SBC_WASM ?? 'web/wasm/sbc-emu.wasm'));
let failed = 0;
const fusedHere = fusedMultiplyAdd();
console.log(`fused multiply-add: ${fusedHere ? 'yes' : 'no'}`);
for (const fused of fusedHere ? [1, 0] : [0]) for (const flags of [0, 1, 2, 3]) for (const len of [1, 24]) {
  let ex, free = [], used = [];
  const env = {
    sbc_disk_read() {}, sbc_host_now_ms: () => performance.now(),
    sbc_jit_compile(ptr, len) {
      ptr >>>= 0;
      const t = ex.__indirect_function_table, inst = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array(ex.memory.buffer).slice(ptr, ptr + len)), { env: { memory: ex.memory, table: t } });
      const idx = free.length ? free.pop() : t.grow(1);
      t.set(idx, inst.exports.f); used.push(idx); return idx;
    },
    sbc_jit_reset() { for (const i of used) free.push(i); used = []; },
  };
  ex = new WebAssembly.Instance(mod, { env }).exports;
  ex.sbc_jit_fused(fused);
  const n = ex.sbc_a64_jit_diff(cases, len, flags, seed * 7919 + flags * 31 + len) >>> 0;
  console.log(`${fused ? 'fused' : 'plain'}, FZ ${flags & 1}, ${flags & 2 ? 'other' : 'host'} NaNs, up to ${len}: ${cases} programs, ${n} differ`);
  if (n) { failed++; console.log('  ' + new TextDecoder().decode(new Uint8Array(ex.memory.buffer).slice(ex.sbc_report_ptr() >>> 0, (ex.sbc_report_ptr() >>> 0) + ex.sbc_report_len()))); }
}
process.exit(failed ? 1 : 0);
