//! Execution mode dispatcher for rWasm-based runtimes.
//!
//! This module defines a thin abstraction over different execution backends
//! (contract vs system runtimes). The goal is to provide a uniform interface
//! for driving execution, memory access, fuel accounting and context handling,
//! while allowing the underlying runtime to differ.
//!
//! From the executor’s point of view, `ExecutionMode` behaves like a tagged
//! union with identical operational semantics.

use crate::RuntimeContext;
use rwasm::{
    v2::{Error, Outcome},
    TrapCode,
};

mod contract_runtime;
pub use contract_runtime::ContractRuntime;
#[cfg(test)]
pub(crate) use contract_runtime::{test_contract_module, test_contract_module_with_memory};

mod system_runtime;
pub use system_runtime::SystemRuntime;

/// The result of a run as the executor accounts for it.
///
/// A pause is [`Outcome::Paused`] alone: a module can hold a trap with the code
/// [`TrapCode::InterruptionCalled`], and that ends the run as any other trap does.
fn run_result(result: Result<Outcome, Error>) -> Result<Outcome, TrapCode> {
    match result {
        Ok(outcome) => Ok(outcome),
        // `_exit` has put the code into the context
        Err(Error::Trap(TrapCode::ExecutionHalted)) => Ok(Outcome::Ended),
        Err(error) => Err(trap_of(error)),
    }
}

/// The trap that a run or an instantiation ended with. The host names an entry that the module has
/// and gives it what it takes, so nothing else can fail there.
fn trap_of(error: Error) -> TrapCode {
    match error {
        Error::Trap(code) | Error::Instantiation { code, .. } => code,
        _ => TrapCode::IllegalOpcode,
    }
}

/// Represents the active execution mode.
///
/// Execution can happen either in a *contract* context (user-deployed code)
/// or in a *system* context (privileged runtimes, precompiles, delegated VMs).
///
/// Both modes expose the same operational surface:
/// execution control, memory access, fuel accounting, and context access.
/// This enum acts as a dynamic dispatcher between them.
#[allow(clippy::large_enum_variant)]
pub enum ExecutionMode {
    /// Contract-level execution runtime.
    ///
    /// Used for regular smart contracts executed in a constrained,
    /// user-controlled environment.
    Contract(ContractRuntime),

    /// System-level execution runtime.
    ///
    /// Used for privileged or delegated runtimes (e.g., EVM/Wasm system
    /// runtimes) that may have different invariants or capabilities.
    System(SystemRuntime),
}

impl ExecutionMode {
    /// Executes the runtime until it finishes, asks for an interruption or traps.
    pub fn execute(&mut self) -> Result<Outcome, TrapCode> {
        match self {
            ExecutionMode::Contract(runtime) => runtime.execute(),
            ExecutionMode::System(runtime) => runtime.execute(),
        }
    }

    /// Resumes execution after an external interruption.
    ///
    /// Typically used after handling a host call or delegated execution,
    /// passing back the exit code and the amount of fuel consumed by
    /// the external component.
    pub fn resume(&mut self, exit_code: i32, fuel_consumed: u64) -> Result<Outcome, TrapCode> {
        match self {
            ExecutionMode::Contract(runtime) => runtime.resume(exit_code, fuel_consumed),
            ExecutionMode::System(runtime) => runtime.resume(exit_code, fuel_consumed),
        }
    }

    /// Writes data into the runtime linear memory.
    ///
    /// The write is bounds-checked according to the runtime’s memory model.
    /// Any violation (out-of-bounds, unmapped memory, etc.) results in a trap.
    pub fn memory_write(&mut self, offset: usize, data: &[u8]) -> Result<(), TrapCode> {
        match self {
            ExecutionMode::Contract(runtime) => runtime.memory_write(offset, data),
            ExecutionMode::System(runtime) => runtime.memory_write(offset, data),
        }
    }

    /// Reads data from the runtime linear memory.
    ///
    /// The provided buffer is filled with bytes starting at `offset`.
    /// Traps if the read exceeds the accessible memory range.
    pub fn memory_read(&mut self, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        match self {
            ExecutionMode::Contract(runtime) => runtime.memory_read(offset, buffer),
            ExecutionMode::System(runtime) => runtime.memory_read(offset, buffer),
        }
    }

    /// Returns the linear memory this frame holds on its own, in bytes.
    ///
    /// Only contract frames report memory here. A `System` runtime executes against a compiled
    /// store that is cached and reused across calls rather than allocated per frame, so charging
    /// its memory to every frame would count one allocation many times over.
    pub fn frame_memory_size_bytes(&self) -> usize {
        match self {
            ExecutionMode::Contract(runtime) => runtime.memory_size_bytes(),
            ExecutionMode::System(_) => 0,
        }
    }

    /// Returns the remaining execution fuel, if fuel metering is enabled.
    ///
    /// Some runtimes may choose not to expose fuel accounting; in that case
    /// `None` is returned.
    pub fn remaining_fuel(&self) -> Option<u64> {
        match self {
            ExecutionMode::Contract(runtime) => runtime.remaining_fuel(),
            ExecutionMode::System(runtime) => runtime.remaining_fuel(),
        }
    }

    /// Provides mutable access to the underlying `RuntimeContext`.
    ///
    /// This is the only sanctioned way to mutate execution context shared
    /// between the executor and the runtime (e.g., call depth, logs, gas
    /// accounting, environment data).
    ///
    /// The closure-based API prevents leaking mutable references outside
    /// the execution boundary.
    pub fn context_mut(&mut self) -> &mut RuntimeContext {
        match self {
            ExecutionMode::Contract(runtime) => runtime.context_mut(),
            ExecutionMode::System(runtime) => runtime.context_mut(),
        }
    }

    /// Provides immutable access to the underlying `RuntimeContext`.
    ///
    /// Intended for inspection and read-only queries without allowing
    /// mutation of consensus-critical state.
    pub fn context(&self) -> &RuntimeContext {
        match self {
            ExecutionMode::Contract(runtime) => runtime.context(),
            ExecutionMode::System(runtime) => runtime.context(),
        }
    }
}
