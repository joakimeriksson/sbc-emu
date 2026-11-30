// A GPU compute launch (the path CUDA takes on the Jetsons: maxwell::compute::check_launch) in the
// browser build, with the site worker's JIT glue: the descriptor and program from memory, the
// shader JIT, the release semaphore, and the same launch again after the CPU's JIT freed the
// function table (an Orin's GPU must hear of that). Needs no fixture.
//   node tests/gpu/orin/wasm-compute.mjs     (SBC_WASM picks another build)
import { readFile } from 'node:fs/promises';
import { runInNewContext } from 'node:vm';

const context = { WebAssembly, TextDecoder, performance, console };
runInNewContext(await readFile('web/worker.js', 'utf8') + '\nfunction setExports(e) { ex = e; }', context);
const { instance } = await WebAssembly.instantiate(await readFile(process.env.SBC_WASM ?? 'web/wasm/sbc-emu.wasm'), {
  env: {
    sbc_disk_read() { throw new Error('unexpected disk read'); },
    sbc_jit_compile: context.jitCompile,
    sbc_jit_reset: context.jitReset,
    sbc_host_now_ms: () => performance.now(),
  },
});
const ex = instance.exports;
context.setExports(ex);
const r = ex.sbc_gpu_compute_check();
const report = new TextDecoder().decode(new Uint8Array(ex.memory.buffer, ex.sbc_shader_jit_report() >>> 0, ex.sbc_shader_jit_report_len()));
console.log(`${r === 0 ? 'PASS' : 'FAIL'}: GPU compute launch in the browser build, ${ex.sbc_shader_jit_blocks()} shader JIT blocks${report ? `: ${report}` : ''}`);
process.exit(r === 0 ? 0 : 1);
