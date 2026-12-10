//! Open type interface to the target-specific licensed engine.
//! The pinned compiler loads the implementation from the verified release artifact.
#![forbid(unsafe_code)]
extern crate arb_core_impl;
pub use arb_core_impl::{dex, router, state, tx};
