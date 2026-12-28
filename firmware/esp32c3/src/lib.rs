#![no_std]
//! Byte storage for the reference board. Tests use a NOR model on the host.

extern crate alloc;

#[cfg(target_arch = "riscv32")]
mod flash;
#[cfg(any(target_arch = "riscv32", test))]
mod slots;
#[cfg(target_arch = "riscv32")]
pub use flash::open;
#[cfg(target_arch = "riscv32")]
pub use slots::CAPACITY;
