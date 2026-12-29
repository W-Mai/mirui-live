#![no_std]
//! Pure, hardware-independent DSP, KV storage codec, sensor math, and CRC helpers
//! for ESP-Mosaico firmware, compiled on both `riscv32imafc` and host test targets.

extern crate alloc;

pub mod pure;

#[cfg(test)]
#[path = "../tests/pure_algorithms.rs"]
mod pure_tests;
