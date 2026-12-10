#![cfg_attr(target_os = "solana", no_std)]

pub mod abi;

#[cfg(feature = "entrypoint")]
mod processor;

#[cfg(feature = "entrypoint")]
pinocchio::program_entrypoint!(processor::execute, 101);
#[cfg(feature = "entrypoint")]
pinocchio::no_allocator!();
#[cfg(all(feature = "entrypoint", target_os = "solana"))]
pinocchio::nostd_panic_handler!();
