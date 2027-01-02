// Whether this engine has relaxed SIMD's multiply-add and it is fused (rounds once): then
// `sbc_jit_fused(1)` lets the A64 JIT use it for FMADD and FMLA. A module of one function,
// (f32, f32, f32) -> f32: the product and sum in every lane.
const code = [0, 0x20, 0, 0xfd, 0x13, 0x20, 1, 0xfd, 0x13, 0x20, 2, 0xfd, 0x13, 0xfd, 0x85, 0x02, 0xfd, 0x1f, 0, 0x0b];
const bytes = new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0, 1, 8, 1, 0x60, 3, 0x7d, 0x7d, 0x7d, 1, 0x7d, 3, 2, 1, 0, 7, 5, 1, 1, 0x66, 0, 0, 10, code.length + 2, 1, code.length, ...code]);
export function fusedMultiplyAdd() {
  try {
    const { f } = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
    // (1 + e)(1 - e) - 1 = -e^2: 0 when the product is rounded first
    const e = 2 ** -23;
    return f(1 + e, 1 - e, -1) === -(e * e);
  } catch { return false; }
}
