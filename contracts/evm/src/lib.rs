//! The EVM runtime contract: executes EVM bytecode for every account that delegates to
//! `PRECOMPILE_EVM_RUNTIME`.
//!
//! This contract is the unit of EVM versioning on Fluent. It is ordinary genesis rWASM code, and
//! `contracts/runtime-upgrade` can replace it on a live chain, so EVM semantics are upgraded
//! forklessly: ship a new runtime and every delegating account follows it immediately. Because
//! of that, the interpreter always runs at a single pinned hardfork (Osaka) instead of tracking
//! the chain's active fork — the deployed runtime version is the fork boundary. See the
//! `fluentbase_evm::evm` module docs for the full rationale before changing this.

#![cfg_attr(target_arch = "wasm32", no_std, no_main)]

extern crate alloc;
extern crate core;

use core::convert::AsRef;
use fluentbase_evm::{
    bytecode::AnalyzedBytecode,
    gas,
    gas::Gas,
    opcodes::interruptable_instruction_table,
    types::{exit_code_from_instruction_result, InterruptionOutcome},
    EthVM, EthereumMetadata, ExecutionResult, InterpreterAction,
};
use fluentbase_sdk::{
    crypto::crypto_keccak256, rwasm_core::N_MAX_RECURSION_DEPTH,
    system::RuntimeInterruptionOutcomeV1, Bytes, ExitCode, HashMap, SystemAPI, B256,
    FUEL_DENOM_RATE,
};
#[cfg(not(feature = "permissive-contract-size"))]
use fluentbase_sdk::{EVM_MAX_CODE_SIZE, EVM_MAX_INITCODE_SIZE};
use spin::{Mutex, MutexGuard, Once};

/// A saved EthVM context we store between calls
#[inline(never)]
fn lock_evm_context<'a>() -> MutexGuard<'a, Frames> {
    static SAVED_EVM_CONTEXT: Once<Mutex<Frames>> = Once::new();
    let mutex =
        SAVED_EVM_CONTEXT.call_once(|| Mutex::new(HashMap::with_capacity(N_MAX_RECURSION_DEPTH)));
    if mutex.is_locked() {
        unreachable!("runtime corruption, can't restore evm context");
    }
    mutex.lock()
}

/// Transforms metadata into analyzed EVM bytecode when possible.
pub(crate) fn evm_bytecode_from_metadata(metadata: &Bytes) -> Option<AnalyzedBytecode> {
    // During self-execution inside constructor the bytecode is not default, instead of
    //  panic, we should return empty bytecode
    if metadata.is_empty() {
        return Some(AnalyzedBytecode::default());
    }
    Some(match EthereumMetadata::read_from_bytes(metadata)? {
        EthereumMetadata::Legacy(bytecode) => {
            AnalyzedBytecode::new(bytecode.bytecode, bytecode.hash)
        }
        EthereumMetadata::Analyzed(bytecode) => bytecode,
    })
}

fn try_restore_interrupted_evm_context<'a, SDK: SystemAPI>(
    context: &'a mut MutexGuard<Frames>,
    sdk: &mut SDK,
) -> Option<&'a mut EthVM> {
    // A special case when runtime returns an interruption with missing runtime data (like balances or storage)
    let outcome = sdk.take_interruption_outcome()?;
    let RuntimeInterruptionOutcomeV1 {
        halted_frame,
        output,
        fuel_consumed,
        fuel_refunded,
        exit_code,
    } = outcome;
    let Some(eth_vm) = context.get_mut(&sdk.unique_key()) else {
        unreachable!("evm: missing cached evm state, can't resume execution")
    };
    // The delegated runtime is pinned to Osaka, which has no state-gas reservoir.
    let mut gas = Gas::new_spent_with_reservoir(fuel_consumed / FUEL_DENOM_RATE, 0);
    gas.record_refund(fuel_refunded / FUEL_DENOM_RATE as i64);
    {
        let dirty_gas = &mut eth_vm.interpreter.gas;
        if !dirty_gas.record_regular_cost(gas.total_gas_spent()) {
            unreachable!("evm: a fatal gas mis-sync between runtimes, this should never happen");
        }
        eth_vm.interpreter.extend.committed_gas = *dirty_gas;
    }
    _ = eth_vm
        .interpreter
        .extend
        .interruption_outcome
        .insert(InterruptionOutcome {
            output,
            gas,
            exit_code,
            halted_frame,
        });
    Some(eth_vm)
}

/// Deploy entry for EVM contracts.
/// Runs init bytecode, enforces EIP-3860, EIP-3541, and EIP-170, charges CODEDEPOSIT gas,
/// then commits the resulting runtime bytecode to metadata.
pub fn deploy_entry<SDK: SystemAPI>(sdk: &mut SDK) -> Result<(), ExitCode> {
    let mut cached_state = lock_evm_context();
    let evm: &mut EthVM = match try_restore_interrupted_evm_context(&mut cached_state, sdk) {
        None => {
            let evm_bytecode_init = sdk.bytes_input();
            // Don't let anyone bypass this check by wrapping EVM bytecode into WASM bytecode
            #[cfg(not(feature = "permissive-contract-size"))]
            if evm_bytecode_init.len() > EVM_MAX_INITCODE_SIZE {
                return Err(ExitCode::CreateContractSizeLimit);
            }
            // Create new analyzed EVM bytecode
            let analyzed_bytecode = AnalyzedBytecode::new(evm_bytecode_init.clone(), B256::ZERO);
            let eth_vm = EthVM::new(sdk.context(), Bytes::new(), analyzed_bytecode.into());
            // Push a new EthVM frame (new frame is created)
            _ = cached_state.insert(sdk.unique_key(), eth_vm.into());
            cached_state.get_mut(&sdk.unique_key()).unwrap()
        }
        Some(evm) => evm,
    };
    let instruction_table = &interruptable_instruction_table::<SDK>();
    match evm.run_step(instruction_table, sdk) {
        InterpreterAction::Return(result) => {
            let committed_gas = evm.interpreter.extend.committed_gas;
            cached_state.remove(&sdk.unique_key());
            let mut result = ExecutionResult {
                result: result.result,
                output: result.output,
                committed_gas,
                gas: result.gas,
            };
            if result.result.is_ok() {
                // EIP-3541 and EIP-170 checks
                if result.output.first() == Some(&0xEF) {
                    return Err(ExitCode::CreateContractStartingWithEF);
                }
                #[cfg(not(feature = "permissive-contract-size"))]
                if result.output.len() > EVM_MAX_CODE_SIZE {
                    return Err(ExitCode::CreateContractSizeLimit);
                }
                let gas_for_code = result.output.len() as u64 * gas::CODEDEPOSIT;
                if !result.gas.record_regular_cost(gas_for_code) {
                    return Err(ExitCode::OutOfFuel);
                }
                let consumed_diff = result.chargeable_fuel();
                sdk.charge_fuel(consumed_diff);
                // We intentionally don't charge gas for these opcodes
                // to keep full compatibility with an EVM deployment process
                let evm_code_hash = crypto_keccak256(result.output.as_ref());
                let analyzed_bytecode = AnalyzedBytecode::new(result.output, evm_code_hash);
                let evm_bytecode = EthereumMetadata::Analyzed(analyzed_bytecode).write_to_bytes();
                sdk.write_contract_metadata(evm_bytecode);
                Ok(())
            } else {
                let consumed_diff = result.chargeable_fuel();
                sdk.charge_fuel(consumed_diff);
                let exit_code = exit_code_from_instruction_result(result.result);
                sdk.write(result.output);
                Err(exit_code)
            }
        }
        InterpreterAction::SystemInterruption => {
            // Always sync gas before doing interruption
            evm.sync_evm_gas(sdk);
            Err(ExitCode::InterruptionCalled)
        }
        InterpreterAction::NewFrame(_) => unreachable!("frames can't be produced"),
    }
}

/// Main entry for executing deployed EVM bytecode.
/// Loads analyzed code from metadata, runs EthVM with call input, settles fuel,
/// and writes the returned data.
#[inline(never)]
pub fn main_entry<SDK: SystemAPI>(sdk: &mut SDK) -> Result<(), ExitCode> {
    let mut cached_state = lock_evm_context();
    let evm: &mut EthVM = match try_restore_interrupted_evm_context(&mut cached_state, sdk) {
        None => {
            let metadata = sdk.contract_metadata();
            let contract_input = sdk.bytes_input();
            // Decode EVM bytecode from metadata
            let Some(code) = code_from_metadata(&metadata) else {
                unreachable!("evm: a valid metadata must be provided")
            };
            let eth_vm = EthVM::new(sdk.context(), contract_input, code);
            // Push a new EthVM frame (new frame is created)
            _ = cached_state.insert(sdk.unique_key(), eth_vm.into());
            cached_state.get_mut(&sdk.unique_key()).unwrap()
        }
        Some(evm) => evm,
    };
    let instruction_table = &interruptable_instruction_table::<SDK>();
    match evm.run_step(instruction_table, sdk) {
        InterpreterAction::Return(result) => {
            evm.sync_evm_gas(sdk);
            cached_state.remove(&sdk.unique_key());
            let exit_code = exit_code_from_instruction_result(result.result);
            sdk.write(result.output);
            Err(exit_code)
        }
        InterpreterAction::SystemInterruption => {
            // Always sync gas before doing interruption
            evm.sync_evm_gas(sdk);
            Err(ExitCode::InterruptionCalled)
        }
        InterpreterAction::NewFrame(_) => unreachable!("evm: frames can't be produced"),
    }
}

// system_entrypoint!(main_entry, deploy_entry);

#[cfg(target_arch = "wasm32")]
mod _fluentbase_entrypoint {
    use ::fluentbase_sdk::{system::SystemContextImpl, RwasmContext};
    #[no_mangle]
    extern "C" fn main() -> i32 {
        // TODO(dmitry123): How we can run some sort of pre-warmup to init resources?
        _ = crate::lock_evm_context();
        _ = fluentbase_evm::evm_gas_params();
        _ = fluentbase_sdk::system::lock_state_context();
        let mut sdk = SystemContextImpl::new(RwasmContext {});
        let result = super::main_entry(&mut sdk);
        let exit_code = sdk.finalize(result);
        ::fluentbase_sdk::BlockListAllocator::gc();
        exit_code.into_i32()
    }
    #[no_mangle]
    extern "C" fn deploy() -> i32 {
        _ = crate::lock_evm_context();
        _ = fluentbase_evm::evm_gas_params();
        _ = fluentbase_sdk::system::lock_state_context();
        let mut sdk = SystemContextImpl::new(RwasmContext {});
        let result = super::deploy_entry(&mut sdk);
        let exit_code = sdk.finalize(result);
        ::fluentbase_sdk::BlockListAllocator::gc();
        exit_code.into_i32()
    }
}
#[cfg(target_arch = "wasm32")]
#[panic_handler]
unsafe fn panic(info: &core::panic::PanicInfo) -> ! {
    use ::fluentbase_sdk::{system::SystemContextImpl, RwasmContext};
    SystemContextImpl::<RwasmContext>::panic_handler(info)
}
#[cfg(target_arch = "wasm32")]
#[global_allocator]
static ALLOCATOR: ::fluentbase_sdk::BlockListAllocator = ::fluentbase_sdk::BlockListAllocator {};
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
fn main() {}

/// The frames that wait. The Wasm moves a whole frame into the map and out of it. It is deployed, so it
/// keeps that; every other build moves a pointer.
#[cfg(target_arch = "wasm32")]
type Frames = HashMap<u32, EthVM>;
#[cfg(not(target_arch = "wasm32"))]
type Frames = HashMap<u32, alloc::boxed::Box<EthVM>>;

/// The codes that are ready to run, for a program that executes a block: it puts a store here when the
/// block begins and takes it away when it ends. Without one nothing is kept, as in the Wasm, whose
/// instance knows of no block.
#[cfg(not(target_arch = "wasm32"))]
pub static READY_CODES: Mutex<Option<fluentbase_evm::ready::ReadyCodes>> = Mutex::new(None);

/// The code of a frame, which runs on a copy with fresh padding: one of its own, or the one that
/// [`READY_CODES`] has of this metadata.
#[cfg(not(target_arch = "wasm32"))]
fn code_from_metadata(metadata: &Bytes) -> Option<fluentbase_evm::ready::ReadyCode> {
    let make = || evm_bytecode_from_metadata(metadata).map(Into::into);
    match &mut *READY_CODES.lock() {
        Some(codes) => codes.of(metadata, make),
        None => make(),
    }
}
#[cfg(target_arch = "wasm32")]
use evm_bytecode_from_metadata as code_from_metadata;
