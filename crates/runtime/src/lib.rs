//! rWASM runtime executor, syscall dispatch, and module cache implementation for Fluentbase.
#![allow(dead_code, unreachable_patterns, unused_macros)]
#![warn(unused_crate_dependencies)]
extern crate alloc;
extern crate core;
#[cfg(test)]
use wat as _;

pub mod built_in;
mod context;
#[cfg(feature = "std")]
mod context_wrapper;
mod crypto;
mod executor;
mod metrics;
mod module_factory;
pub mod runtime;
pub mod session;
pub mod syscall_handler;

pub use context::*;
#[cfg(feature = "std")]
pub use context_wrapper::*;
pub use executor::{default_runtime_executor, RuntimeExecutor};

pub mod verified_code;
pub use verified_code::{VerifiedCode, VerifiedCodeError};
