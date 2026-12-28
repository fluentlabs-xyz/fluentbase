//! Contract execution runtime.
//!
//! This module implements the execution of user-deployed contracts
//! in the rWasm environment. It is responsible for:
//! - selecting the correct entrypoint (`main` vs. `deploy`),
//! - wiring syscalls via the runtime syscall handler,
//! - driving execution and resumption,
//! - mediating access to linear memory, fuel, and runtime context.
//!
//! Contracts are untrusted, and always run on rWasm's interpreter.

use super::{run_result, trap_of};
use crate::{syscall_handler::runtime_syscall_handler, RuntimeContext};
use fluentbase_types::entry_of_state;
use rwasm::{
    v2::{Instance, InstanceConfig, Module, Outcome},
    StoreTr, TrapCode, UntypedValue,
};
use std::sync::Arc;

#[cfg(test)]
pub(crate) fn test_contract_module_with_memory(initial_pages: u32) -> Arc<Module> {
    test_contract_module(&format!(
        r#"(module
            (memory (export "memory") {initial_pages})
            (func (export "main"))
            (func (export "deploy")))"#
    ))
}

/// The module that a deployment of `wat` stores.
#[cfg(test)]
pub(crate) fn test_contract_module(wat: &str) -> Arc<Module> {
    let wasm = wat::parse_str(wat).expect("test WAT must be valid");
    let compiled = fluentbase_types::compile_wasm_to_rwasm(&wasm);
    Arc::new(compiled.expect("test WAT must be deployable").module)
}

/// Runtime responsible for executing a single contract invocation.
///
/// A single instance corresponds to one logical contract execution
/// (call or deployment).
pub struct ContractRuntime {
    /// The memory, globals and fuel of the contract, and the associated `RuntimeContext`.
    instance: Instance<RuntimeContext>,

    /// The place of the function to execute among the entries of the module, by the contract state
    /// (`main` for calls, `deploy` for deployments).
    entry: usize,
}

impl ContractRuntime {
    /// Instantiates `module` for one invocation with the state of `ctx`.
    ///
    /// # Panics
    ///
    /// Panics if the contract state is neither `STATE_MAIN` nor `STATE_DEPLOY`.
    pub fn new(
        module: Arc<Module>,
        ctx: RuntimeContext,
        fuel_limit: Option<u64>,
    ) -> Result<Self, TrapCode> {
        let Some(entry) = entry_of_state(ctx.state) else {
            unreachable!("a contract is deployed or called")
        };
        let config = InstanceConfig {
            fuel_limit,
            ..InstanceConfig::default()
        };
        let instance =
            Instance::with_config(module, ctx, runtime_syscall_handler, config).map_err(trap_of)?;
        Ok(Self { instance, entry })
    }

    /// Executes the function of the contract state, with no arguments and no direct return values.
    ///
    /// A contract that has none for this state ends at once.
    pub fn execute(&mut self) -> Result<Outcome, TrapCode> {
        run_result(self.instance.execute(self.entry, &[], &mut []))
    }

    /// Resumes contract execution after an external interruption.
    ///
    /// This is typically called after handling a syscall or delegated
    /// execution. The provided `exit_code` is passed back into the runtime,
    /// and `fuel_consumed` is charged before resuming execution.
    pub fn resume(&mut self, exit_code: i32, fuel_consumed: u64) -> Result<Outcome, TrapCode> {
        self.instance.try_consume_fuel(fuel_consumed)?;
        let returned = [UntypedValue::from(exit_code)];
        run_result(self.instance.resume(&returned, &mut []))
    }

    /// Writes data into the contract linear memory.
    ///
    /// Performs bounds checking according to the underlying memory model.
    /// Out-of-bounds writes result in a trap.
    pub fn memory_write(&mut self, offset: usize, data: &[u8]) -> Result<(), TrapCode> {
        self.instance.memory_write(offset, data)
    }

    /// Reads data from the contract linear memory.
    ///
    /// Fills `buffer` with bytes starting at `offset`.
    /// Traps if the read exceeds accessible memory.
    pub fn memory_read(&mut self, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        self.instance.memory_read(offset, buffer)
    }

    /// Reads a suspended invocation's input after bounds checking, before allocation.
    pub(crate) fn memory_read_into_vec(
        &mut self,
        offset: usize,
        length: usize,
    ) -> Result<Vec<u8>, TrapCode> {
        self.instance.memory_read_into_vec(offset, length)
    }

    /// Returns the linear memory currently allocated to this frame, in bytes.
    ///
    /// The instance owns this memory for as long as the frame is alive — including while the frame
    /// sits suspended waiting to be resumed — so this is the quantity a caller must sum to bound
    /// the memory held simultaneously across a call chain.
    pub fn memory_size_bytes(&self) -> usize {
        self.instance.memory().len()
    }

    /// Returns the remaining execution fuel if it is limited.
    pub fn remaining_fuel(&self) -> Option<u64> {
        self.instance.remaining_fuel()
    }

    /// Provides mutable access to the runtime context.
    ///
    /// This is the only supported way to mutate execution-scoped state
    /// such as logs, gas accounting, call depth, or environment data.
    pub fn context_mut(&mut self) -> &mut RuntimeContext {
        self.instance.data_mut()
    }

    /// Provides immutable access to the runtime context.
    ///
    /// Intended for inspection and read-only queries.
    pub fn context(&self) -> &RuntimeContext {
        self.instance.data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rwasm::{FuelCosts, N_BYTES_PER_MEMORY_PAGE, N_DEFAULT_MAX_MEMORY_PAGES};

    fn initial_memory_fuel(initial_memory_pages: u32) -> Result<u64, TrapCode> {
        let initial_memory_bytes = initial_memory_pages
            .checked_mul(N_BYTES_PER_MEMORY_PAGE)
            .ok_or(TrapCode::MemoryOutOfBounds)?;
        Ok(u64::from(FuelCosts::fuel_for_bytes(initial_memory_bytes)))
    }

    fn runtime(initial_pages: u32, fuel_limit: u64) -> Result<ContractRuntime, TrapCode> {
        ContractRuntime::new(
            test_contract_module_with_memory(initial_pages),
            RuntimeContext::default(),
            Some(fuel_limit),
        )
    }

    /// An instantiation costs its initial memory and nothing else, one fuel for 64 bytes.
    #[test]
    fn meters_initial_memory_before_instantiation() {
        for initial_pages in [1, N_DEFAULT_MAX_MEMORY_PAGES - 1] {
            let memory_fuel = initial_memory_fuel(initial_pages).unwrap();
            let runtime = runtime(initial_pages, memory_fuel + 10).unwrap();
            assert_eq!(runtime.remaining_fuel(), Some(10));
            assert_eq!(
                runtime.memory_size_bytes(),
                initial_pages as usize * N_BYTES_PER_MEMORY_PAGE as usize
            );
        }
    }

    #[test]
    fn rejects_maximum_initial_memory_before_allocation_when_underfunded() {
        let initial_pages = N_DEFAULT_MAX_MEMORY_PAGES - 1;
        let memory_fuel = initial_memory_fuel(initial_pages).unwrap();
        let error = runtime(initial_pages, memory_fuel - 1)
            .err()
            .expect("underfunded initial memory must fail before instantiation");

        assert_eq!(error, TrapCode::OutOfFuel);
    }
}
