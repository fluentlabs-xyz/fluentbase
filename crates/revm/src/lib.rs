//! Rwasm-specific constants, types, and helpers.
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(not(feature = "std"))]
extern crate alloc as std;

mod api;
mod bridge;
mod built_in;
mod eip2935;
mod evm;
mod executor;
mod gas;
mod handler;
mod inspector;
mod precompiles;
pub mod preimages;
mod result;
mod stored_module;
mod syscall;
#[cfg(test)]
mod tests;
mod types;

pub use api::*;
pub use evm::{RwasmEvm, RwasmEvmOptions};
pub use handler::*;
pub use precompiles::*;
pub use result::*;
pub use revm;
use rwasm as _;
