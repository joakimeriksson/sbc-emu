//! ARMv8.0-A AArch64 core (Cortex-A72 identity): integer ISA, system registers, exceptions
//! EL0–EL3, stage-1 MMU (4 KiB granule), FP/SIMD load/store. Interpreter first; a block cache
//! and JIT can follow esp32sim's pattern once the interpreter is the oracle.
mod aarch32;
mod cpu;
mod crypto;
mod exec;
pub mod fpu;
pub mod jit;
mod jit_wasm;
#[cfg(target_arch = "wasm32")]
pub use jit_wasm::resets as wasm_jit_resets;
pub mod mmu;
mod neon;
mod simd;
pub mod sysreg;
pub mod timing;

pub use cpu::{Cpu, CpuProfile, Exc, UNBOUNDED};
