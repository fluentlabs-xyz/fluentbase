use crate::{
    api::RwasmFrame,
    built_in::{process_built_in_run, Caller},
    eip2935::eip2935_compute_storage_keys,
    inspector::inspect_syscall,
    stored_module::module_to_store,
    syscall::{execute_rwasm_interruption, DefaultRuntimeExecutorMemoryReader, MemoryReaderTr},
    ExecutionResult, NextAction,
};
use alloy_primitives::{Address, Log, LogData};
use fluentbase_evm::types::{exit_code_from_instruction_result, instruction_result_from_exit_code};
use fluentbase_runtime::{
    built_in::{built_in, Answer, BuiltInRuntime, Frame},
    default_runtime_executor,
    syscall_handler::{syscall_exec_code, syscall_resume_impl},
    RuntimeContext, RuntimeExecutor,
};
use fluentbase_sdk::{
    bincode, is_delegated_runtime_address, is_execute_using_system_runtime, keccak256,
    system::{
        JournalLog, RuntimeExecutionOutcomeV1, RuntimeInterruptionOutcomeV1, RuntimeNewFrameInputV1,
    },
    universal_token::erc20_compute_storage_keys,
    BlockContextV1, Bytes, ContractContextV1, ExitCode, SharedContextInput, SharedContextInputV1,
    SyscallInvocationParams, TxContextV1, FUEL_DENOM_RATE, PRECOMPILE_EIP2935,
    PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME, STATE_DEPLOY, STATE_MAIN, U256,
};
use revm::{
    bytecode::{opcode, ownable_account::OwnableAccountBytecode, Bytecode},
    context::{
        journaled_state::TransferError, Block, Cfg, ContextError, ContextTr, JournalTr, Transaction,
    },
    context_interface::journaled_state::JournalLoadError,
    handler::{
        system_interruption::{SystemInterruptionInputs, SystemInterruptionOutcome},
        FrameData,
    },
    interpreter::{
        interpreter::ExtBytecode,
        interpreter_types::{InputsTr, ReturnData, RuntimeFlag, StackTr},
        return_ok, return_revert, CallInput, FrameInput, Gas, InstructionResult,
    },
    Database, Inspector,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec,
    vec::Vec,
};
use tracing::warn;

fn out_of_fuel_with_current_gas(gas: &mut Gas) -> NextAction {
    gas.spend_all();
    NextAction::out_of_fuel(*gas)
}

fn should_overwrite_delegated_bytecode<'a, CTX: ContextTr>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    next_action: &'a NextAction,
) -> Result<Option<&'a ExecutionResult>, ContextError<<CTX::Db as Database>::Error>> {
    // If we’re about to create a new EVM frame (call/create), return to the handler immediately.
    let interpreter_result = match next_action {
        NextAction::NewFrame(_) => return Ok(None),
        NextAction::Return(result) => result,
        NextAction::InterruptionResult => unreachable!(),
    };

    // The bytecode overwrite flow only makes sense on CREATE frames.
    let create_frame = match &frame.data {
        FrameData::Call(_) => return Ok(None),
        FrameData::Create(frame) => frame,
    };

    // Make sure errors are handled before any post-processing.
    //
    // This is especially important for the EVM, because a failing deployment can still "return"
    // arbitrary bytes, and we must not treat them as executable bytecode.
    if !interpreter_result.result.is_ok() {
        return Ok(None);
    }

    // If the deployed "bytecode" starts with 0xEF, treat it as an rWasm signature
    // (bytecode override path). We only allow this when the deployed contract is an
    // OwnableAccount whose owner address is a delegated runtime address.
    let overwrite_delegated_bytecode_with_rwasm =
        if interpreter_result.output.first() == Some(&0xEF) {
            let account = ctx
                .journal_mut()
                .load_account_with_code(create_frame.created_address)?;
            match account.data.info.code.as_ref() {
                Some(Bytecode::OwnableAccount(ownable_account_bytecode)) => {
                    is_delegated_runtime_address(&ownable_account_bytecode.owner_address)
                }
                Some(_) | None => false,
            }
        } else {
            false
        };

    if overwrite_delegated_bytecode_with_rwasm {
        Ok(Some(interpreter_result))
    } else {
        Ok(None)
    }
}

/// Execute a single `RwasmFrame` until it:
/// - returns to its caller,
/// - requests a new EVM frame (e.g. an internal CALL/CREATE), or
/// - yields an interruption that must be serviced by the host (syscall trampoline).
///
/// This is the "driver loop" for rWasm execution inside the REVM handler.
///
/// ## Important behaviors
/// - Interruption handling is *re-entrant*: we may resume execution multiple times until the
///   frame settles into a final `Return`/`NewFrame`.
/// - Create frames have a special post-processing path: if the deployed bytecode indicates
///   an ownable/delegated runtime wrapper, we may overwrite the deployed code with a native
///   rWasm module and re-run constructor logic under rWasm.
pub(crate) fn run_rwasm_loop<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    mut inspector: Option<&mut INSP>,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    // Keep executing until the frame produces a stable next action.
    // `NextAction::InterruptionResult` is an internal "continue the loop" signal.
    let next_action = loop {
        let next_action = if let Some(interruption_outcome) = frame.take_interrupted_outcome() {
            // We previously yielded a syscall interruption; resume from the saved host outcome.
            execute_rwasm_resume(frame, ctx, interruption_outcome, inspector.as_mut())
        } else {
            // Normal execution path (no outstanding interruption).
            execute_rwasm_frame(frame, ctx, inspector.as_mut())
        }?;
        match next_action {
            NextAction::InterruptionResult => continue,
            _ => break next_action,
        }
    };

    // Some system contracts (e.g., Wasm) can replace the deployed bytecode after deployment.
    // We use this to translate user-supplied Wasm into rWasm, so the contract runs under the rWasm runtime.
    if let Some(interpreter_result) =
        should_overwrite_delegated_bytecode::<CTX>(frame, ctx, &next_action)?
    {
        // Split the deployment output into:
        // - the rWasm module (prefix)
        // - constructor parameters (suffix)
        // Check `contracts/wasm/lib.rs` for more
        let Some((rwasm_module, bytes_read)) = module_to_store(interpreter_result.output.as_ref())
        else {
            return Ok(NextAction::error(
                ExitCode::MalformedBuiltinParams,
                interpreter_result.gas,
            ));
        };
        let (rwasm_module_raw, constructor_params_raw) = (
            interpreter_result.output.slice(..bytes_read),
            interpreter_result.output.slice(bytes_read..),
        );

        // Note: it never panics, because we check the created address
        //  inside the `should_overwrite_delegated_bytecode` function.
        let created_address = frame.data.created_address().unwrap();

        // Replace the deployed bytecode with rWasm.
        let bytecode_hash = keccak256(rwasm_module_raw.as_ref());
        let bytecode = Bytecode::new_rwasm(rwasm_module, Some(rwasm_module_raw));
        ctx.journal_mut()
            .set_code(created_address, bytecode.clone());

        // Reconfigure the interpreter so it re-runs the constructor under rWasm,
        // using the leftover bytes as input.
        frame.interpreter.input.input = CallInput::Bytes(constructor_params_raw);
        frame.interpreter.bytecode = ExtBytecode::new_with_hash(bytecode, bytecode_hash);
        frame.interpreter.gas = interpreter_result.gas;
        // Clear any execution leftovers: we are effectively restarting the frame.
        frame.interpreter.input.bytecode_address = None;
        frame.interpreter.input.account_owner = None;
        frame.interpreter.stack.clear();
        frame.interpreter.return_data.clear();
        frame.interpreter.memory.free_child_context();

        // Re-run the `deploy` function using rWasm with new bytecode (for constructor execution).
        // Recursion is checked inside `should_overwrite_delegated_bytecode`, where we verify
        // that delegated ownership is presented (we remove ownership by replacing the bytecode).
        return run_rwasm_loop(frame, ctx, inspector);
    }

    Ok(next_action)
}

/// Execute the current rWasm frame until it halts or yields an interruption/new-frame.
///
/// This function:
/// - Builds the runtime "shared context" payload (block/tx/contract).
/// - Optionally packs extra state (storage/balances) for system runtime contracts.
/// - Executes rWasm via `syscall_exec_code`.
/// - Denominates fuel to EVM gas and charges gas/refund.
/// - Routes the exit code into either a normal halt or a syscall interruption trampoline.
fn execute_rwasm_frame<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    mut inspector: Option<&mut INSP>,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    let interpreter = &mut frame.interpreter;
    let is_create: bool = matches!(frame.input, FrameInput::Create(..));

    // `bytecode_address` is the address from which we fetched code; if not set, fall back to
    // the target address (typical CALL semantics).
    let bytecode_address = interpreter
        .input
        .bytecode_address()
        .cloned()
        .unwrap_or_else(|| interpreter.input.target_address());

    let mut ownable_account_metadata: Option<Bytes> = None;

    // Special case: OwnableAccount bytecode supports delegation to another runtime.
    //
    // Important: this must run after EIP-7702 resolution; otherwise delegation from EVM accounts
    // in Fluent mode will not work correctly.
    if let Bytecode::OwnableAccount(ownable_bytecode) = &*interpreter.bytecode {
        // Expose the delegated owner to downstream components (e.g. inspectors/tracing).
        interpreter.input.account_owner = Some(ownable_bytecode.owner_address);
        ownable_account_metadata = Some(ownable_bytecode.metadata.clone());

        // Replace the executing bytecode with the delegated account's code.
        let account = &ctx
            .journal_mut()
            .load_account_with_code(ownable_bytecode.owner_address)?
            .info;
        let bytecode = account.code.clone().unwrap_or_default();
        interpreter.bytecode = ExtBytecode::new_with_hash(bytecode, account.code_hash);
    }

    // The shared context (block/tx/contract) that the runtime expects.
    //
    // The active hardfork is deliberately absent: delegated runtimes pin their own spec and are
    // versioned by contract upgrade instead of fork activation (see the `fluentbase_evm::evm`
    // module docs), so there is nothing here for them to follow.
    //
    // EIP-4844 blob fields are absent for a different reason: Fluent does not support blob
    // transactions at all, so there is no value to carry (see `SharedContextInputV1::tx`).
    let context_input = SharedContextInputV1 {
        block: BlockContextV1 {
            chain_id: ctx.cfg().chain_id(),
            coinbase: ctx.block().beneficiary(),
            timestamp: ctx.block().timestamp().as_limbs()[0],
            number: ctx.block().number().as_limbs()[0],
            difficulty: ctx.block().difficulty(),
            // Every supported chain spec is post-merge, so `prevrandao` is always present; a
            // missing value (a chain spec without Paris) must not take the node down.
            prev_randao: ctx.block().prevrandao().unwrap_or_default(),
            gas_limit: ctx.block().gas_limit(),
            base_fee: U256::from(ctx.block().basefee()),
        },
        tx: TxContextV1 {
            gas_limit: ctx.tx().gas_limit(),
            nonce: ctx.tx().nonce(),
            gas_price: U256::from(ctx.tx().gas_price()),
            gas_priority_fee: ctx.tx().max_priority_fee_per_gas().map(|v| U256::from(v)),
            origin: ctx.tx().caller(),
            value: ctx.tx().value(),
        },
        contract: ContractContextV1 {
            address: interpreter.input.target_address(),
            bytecode_address,
            caller: interpreter.input.caller_address,
            is_static: interpreter.runtime_flag.is_static(),
            value: interpreter.input.call_value,
            gas_limit: interpreter.gas.remaining(),
        },
    };

    // Extract call data / initcode input bytes.
    let input = interpreter.input.input.bytes(ctx);

    let target_address = interpreter.input.target_address();
    let caller_address = interpreter.input.caller_address();

    // Disallow delegated runtime addresses as call targets or bytecode sources.
    //
    // Rationale: allowing direct interaction could enable non-standard state access patterns.
    // If we ever relax this, we should do it with explicit invariants and a security review.
    if is_delegated_runtime_address(&target_address)
        || is_delegated_runtime_address(&bytecode_address)
    {
        return Ok(NextAction::error(
            ExitCode::NotSupportedBytecode,
            interpreter.gas,
        ));
    }

    let effective_bytecode_address = interpreter.input.effective_bytecode_address();

    // DANGER: ask this only after the refusal above. Called directly, a built-in runtime would see
    // no code and succeed, where the chain halts the frame.
    let code_hash = interpreter.bytecode.hash();
    let built_in = |hash| Some((hash, built_in(&effective_bytecode_address, hash)?));
    if let Some((code_hash, runtime)) = code_hash.and_then(built_in) {
        let start = Frame {
            code_hash,
            is_create,
            metadata: ownable_account_metadata.unwrap_or_default(),
            input,
            context: context_input,
        };
        let mut root = Caller {
            frame,
            ctx,
            inspector: inspector.as_deref_mut(),
        };
        let run = runtime.start(start, &mut root);
        return process_built_in_run(frame, ctx, inspector, run);
    }

    let mut contract_input = SharedContextInput::V1(context_input)
        .encode()
        .expect("revm: unable to encode shared context input")
        .to_vec();

    // System runtime contracts can request preloaded state.
    // For certain known precompiles we compute a deterministic set of storage keys.
    let mut preloaded_slot_costs: Vec<(U256, u64)> = vec![];
    if is_execute_using_system_runtime(&effective_bytecode_address) {
        let block_number = ctx.block().number().as_limbs()[0];

        // Collect EVM access list information (addresses, storage slots).
        // Note: the runtime does not yet fully support EVM access lists; we only use the
        // address list for balance prefetch and use custom per-precompile storage keys below.
        let mut storage_list: Vec<U256> = match effective_bytecode_address {
            // Override storage keys for known system runtimes, based on calldata and context.
            PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME => {
                erc20_compute_storage_keys(input.as_ref(), &caller_address, is_create)
                    .unwrap_or_default()
            }
            PRECOMPILE_EIP2935 => {
                eip2935_compute_storage_keys(input.as_ref(), &caller_address, block_number)
                    .unwrap_or_default()
            }
            _ => {
                // TODO(dmitry123): Add support for pre-loading for some storage slots to EVM runtime
                /*let mut storage_list: Vec<U256> = vec![];
                if let Some(access_list) = ctx.tx().access_list() {
                    for x in access_list {
                        storage_list.extend(x.storage_slots().map(|v| U256::from_be_bytes(v.0)));
                    }
                };
                storage_list*/

                // Note: we do not use the EVM storage access list for runtime yet.
                vec![]
            }
        };

        // Charge and preload each storage slot only once.
        let mut unique_storage_keys = BTreeSet::new();
        storage_list.retain(|key| unique_storage_keys.insert(*key));

        // Prefetch storage values.
        let mut storage = BTreeMap::<U256, U256>::new();
        for k in storage_list {
            let skip_cold =
                interpreter.gas.remaining() < ctx.cfg().gas_params().cold_storage_cost();
            let state_load = ctx
                .journal_mut()
                .sload_skip_cold_load(target_address, k, skip_cold);
            match state_load {
                // We have enough gas to execute the cold sload
                Ok(data) => {
                    let gas_cost = if data.is_cold {
                        ctx.cfg().gas_params().cold_storage_cost()
                    } else {
                        ctx.cfg().gas_params().warm_storage_read_cost()
                    };
                    // We charge for gas in advance because we don't charge inside system contracts.
                    // Note: this SLOAD-priced preload is the *only* storage gas charged for
                    // system-runtime writes — see the FLU-1160 note above the `sstore` commit
                    // loop in `process_runtime_execution_outcome` for why no SSTORE write cost
                    // is charged on commit.
                    if !interpreter.gas.record_regular_cost(gas_cost) {
                        return Ok(out_of_fuel_with_current_gas(&mut interpreter.gas));
                    }
                    _ = storage.insert(k, data.data);
                    preloaded_slot_costs.push((k, gas_cost));
                }
                // We need more gas to execute the cold sload
                Err(JournalLoadError::ColdLoadSkipped) => {
                    return Ok(out_of_fuel_with_current_gas(&mut interpreter.gas))
                }
                // Return database error
                Err(JournalLoadError::DBError(err)) => return Err(ContextError::Db(err)),
            }
        }

        // Extract target account balance
        // let target_balance =
        //     match ctx
        //         .journal_mut()
        //         .load_account_info_skip_cold_load(target_address, false, false)
        //     {
        //         Ok(target_account) => Some(target_account.balance),
        //         // We need more gas to execute the cold sload
        //         Err(JournalLoadError::ColdLoadSkipped) => {
        //             return Ok(NextAction::out_of_fuel(Gas::new_spent(
        //                 interpreter.gas.remaining(),
        //             )))
        //         }
        //         // Return database error
        //         Err(JournalLoadError::DBError(err)) => return Err(ContextError::Db(err)),
        //     };

        // Wrap everything into the system-runtime new-frame input format.
        let new_frame_input = RuntimeNewFrameInputV1 {
            metadata: ownable_account_metadata.unwrap_or_default(),
            input,
            context: contract_input.into(),
            storage: Some(storage),
            // balance: target_balance,
        };
        let new_frame_input =
            bincode::encode_to_vec(&new_frame_input, bincode::config::legacy()).unwrap();
        contract_input = new_frame_input;
    } else {
        // Non-system runtime: context bytes + raw input bytes.
        contract_input.extend_from_slice(&input);
    }

    // We only expect rWasm bytecode at this point.
    let rwasm_bytecode = match &*interpreter.bytecode {
        Bytecode::Rwasm(bytecode) => bytecode.clone(),
        _ => {
            #[cfg(feature = "std")]
            eprintln!(
                "WARNING: unexpected bytecode type; this should never happen: {:?}",
                interpreter.bytecode
            );
            return Ok(NextAction::error(
                ExitCode::NotSupportedBytecode,
                interpreter.gas,
            ));
        }
    };

    let code_hash = interpreter.bytecode.hash().unwrap();
    // DANGER: no error may come out of this. On a code that does not decode a node stops, so a
    // frame that ends with one would be a result that the chain does not have.
    let module = || match rwasm_bytecode.module() {
        Ok(module) => module.clone(),
        Err(error) => panic!("code {code_hash}: {error}"),
    };

    // Fuel is denominated later into EVM gas.
    // The multiplication can overflow in pathological cases; saturate to u64::MAX.
    let fuel_limit = interpreter.gas.remaining().saturating_mul(FUEL_DENOM_RATE);

    // Execute rwasm entrypoint for this frame.
    let mut runtime_context = RuntimeContext::default();
    let (fuel_consumed, fuel_refunded, exit_code) = syscall_exec_code(
        &mut runtime_context,
        code_hash,
        interpreter.input.account_owner.unwrap_or(bytecode_address),
        module,
        Cow::Owned(contract_input),
        fuel_limit,
        if is_create { STATE_DEPLOY } else { STATE_MAIN },
    );

    // Convert consumed fuel into gas to charge inside REVM.
    // On some networks we floor vs. ceil; keep the behavior feature-gated.
    let gas_consumed = fuel_consumed.div_ceil(FUEL_DENOM_RATE);

    // Charge gas. If we cannot, halt with out-of-fuel. The halt ends the frame, so a runtime the
    // guest suspended under a positive exit code must not stay saved.
    if !interpreter.gas.record_regular_cost(gas_consumed) {
        forget_suspended_runtime(exit_code);
        return Ok(NextAction::error(ExitCode::OutOfFuel, interpreter.gas));
    }

    // Apply refunds. Runtime refund is in fuel; denominate to gas refund units.
    interpreter
        .gas
        .record_refund(fuel_refunded / FUEL_DENOM_RATE as i64);

    // Extract return data from the execution context.
    let return_data: Bytes = runtime_context.execution_result.return_data.into();

    process_exec_result(
        frame,
        ctx,
        inspector,
        exit_code,
        return_data,
        Some(preloaded_slot_costs),
    )
}

/// Resume execution after a host-serviced interruption.
///
/// The interruption outcome contains:
/// - the saved syscall inputs (call_id, params, gas snapshot),
/// - the REVM "halted frame" state for system-runtime v2,
/// - the call result (output + REVM instruction result + gas accounting).
///
/// This function re-enters the runtime via `syscall_resume_impl`, charges gas, and then
/// routes the final result through the normal halt path.
pub(crate) fn execute_rwasm_resume<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    interruption_outcome: SystemInterruptionOutcome,
    mut inspector: Option<&mut INSP>,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    let SystemInterruptionOutcome {
        inputs,
        result,
        halted_frame,
        ..
    } = interruption_outcome;
    let SystemInterruptionInputs {
        call_id,
        fuel16_ptr,
        preloaded_slot_costs,
        ..
    } = inputs;

    let effective_bytecode_address = frame.interpreter.input.effective_bytecode_address();
    // The frame's own code, which it started with: the account may have another by now.
    let code_hash = frame.interpreter.bytecode.hash();
    let built_in = code_hash.and_then(|hash| built_in(&effective_bytecode_address, hash));

    // `result` is expected to exist if we got here; interruption plumbing guarantees it.
    // If the handler failed to fill it, halt the transaction deterministically instead of
    // panicking: with `panic = "abort"` a panic here would kill the node.
    let Some(result) = result else {
        assert!(built_in.is_none(), "a built-in runtime waits for an answer");
        warn!(
            call_id,
            "revm: missing interruption result on resume, halting frame"
        );
        default_runtime_executor().forget_runtime(call_id);
        return Ok(NextAction::error(
            ExitCode::UnknownError,
            frame.interpreter.gas,
        ));
    };
    let outcome = runtime_answer(result, halted_frame);

    if let Some(runtime) = built_in {
        let answer = Answer {
            is_create: matches!(frame.input, FrameInput::Create(..)),
            outcome,
        };
        let mut root = Caller {
            frame,
            ctx,
            inspector: inspector.as_deref_mut(),
        };
        let run = BuiltInRuntime::<SharedContextInputV1>::resume(&runtime, answer, &mut root);
        return process_built_in_run(frame, ctx, inspector, run);
    }

    let (fuel_consumed, fuel_refunded) = (outcome.fuel_consumed, outcome.fuel_refunded);
    let exit_code = outcome.exit_code;
    let outcome: Vec<u8> = if is_execute_using_system_runtime(&effective_bytecode_address) {
        bincode::encode_to_vec(&outcome, bincode::config::legacy()).unwrap()
    } else {
        // `Bytes` hands its buffer back without copying when nothing else references it.
        outcome.output.into()
    };

    // Resume inside the runtime.
    let mut runtime_context = RuntimeContext::default();
    let Ok((fuel_consumed, fuel_refunded, exit_code)) = syscall_resume_impl(
        &mut runtime_context,
        call_id,
        outcome,
        exit_code.into_i32(),
        fuel_consumed,
        fuel_refunded,
        fuel16_ptr,
    ) else {
        // Note: this should never happen, because we always call resume here at 0 depth level, but
        //  it's the only error that can be triggered inside. Halt deterministically instead of
        //  panicking: with `panic = "abort"` a panic here would kill the node.
        warn!(
            call_id,
            "revm: received exit code from resume, halting frame"
        );
        default_runtime_executor().forget_runtime(call_id);
        return Ok(NextAction::error(
            ExitCode::UnknownError,
            frame.interpreter.gas,
        ));
    };

    let return_data: Bytes = runtime_context.execution_result.return_data.into();

    // Convert consumed fuel into gas for REVM.
    let gas_consumed = fuel_consumed.div_ceil(FUEL_DENOM_RATE);

    // Charge gas for the resumed segment. The halt ends the frame, so a runtime the resumed
    // segment suspended under a positive exit code must not stay saved.
    if !frame.interpreter.gas.record_regular_cost(gas_consumed) {
        forget_suspended_runtime(exit_code);
        return Ok(NextAction::error(
            ExitCode::OutOfFuel,
            frame.interpreter.gas,
        ));
    }

    // Accumulate refunds (maybe forwarded through interruptions).
    frame
        .interpreter
        .gas
        .record_refund(fuel_refunded / FUEL_DENOM_RATE as i64);

    let result = process_exec_result::<CTX, INSP>(
        frame,
        ctx,
        inspector,
        exit_code,
        return_data,
        preloaded_slot_costs,
    )?;

    // If the interruption resolves to a final return, forget the saved runtime state;
    // otherwise we risk retaining contexts longer than necessary. `resume` already removed
    // `call_id` itself; the runtime that may still be saved is the one the resumed segment
    // suspended under the new exit code.
    if matches!(&result, NextAction::Return(_)) {
        default_runtime_executor().forget_runtime(call_id);
        forget_suspended_runtime(exit_code);
    }

    Ok(result)
}

/// What the runtime gets for an interruption that ended so.
pub(crate) fn runtime_answer(
    result: ExecutionResult,
    halted_frame: bool,
) -> RuntimeInterruptionOutcomeV1 {
    // Convert REVM gas accounts into runtime fuel units.
    let fuel_consumed = result.gas.total_gas_spent().saturating_mul(FUEL_DENOM_RATE);
    let fuel_refunded = result
        .gas
        .refunded()
        .checked_mul(FUEL_DENOM_RATE as i64)
        .unwrap_or(i64::MAX);

    // Map REVM instruction result to runtime exit codes.
    //
    // Safety notes:
    // - We can safely convert into i32 here (exit codes are constrained by design).
    // - We avoid passing through arbitrary REVM error codes except OOG-class errors.
    let exit_code: ExitCode = match result.result {
        return_ok!() => ExitCode::Ok,
        return_revert!() => ExitCode::Panic,
        err => exit_code_from_instruction_result(err),
    };

    RuntimeInterruptionOutcomeV1 {
        halted_frame,
        output: result.output,
        fuel_consumed,
        fuel_refunded,
        exit_code,
    }
}

/// Drops the runtime a guest suspended under `exit_code`, if that exit code is a call id.
///
/// Positive exit codes identify a saved runtime awaiting resumption. Every path that ends the
/// frame without servicing that interruption has to drop it: the executor only clears saved
/// runtimes at the next transaction, and their memory counts against the in-flight limit that
/// admits later rWasm calls of the same transaction.
fn forget_suspended_runtime(exit_code: i32) {
    if exit_code > 0 {
        default_runtime_executor().forget_runtime(exit_code as u32);
    }
}

/// If the currently executing bytecode address holds an `OwnableAccount` that delegates to the
/// system runtime, return its decoded bytecode so we can mutate/commit metadata updates.
///
/// Note: this reads code from journal, so callers should be careful to keep journal ordering
/// consistent with REVM semantics.
pub(crate) fn get_ownable_account_mut<'a, CTX: ContextTr + 'a>(
    frame: &'a mut RwasmFrame,
    ctx: &'a mut CTX,
) -> Result<Option<Arc<OwnableAccountBytecode>>, ContextError<<CTX::Db as Database>::Error>> {
    let bytecode_address = frame
        .interpreter
        .input
        .bytecode_address()
        .cloned()
        .unwrap_or_else(|| frame.interpreter.input.target_address());

    let bytecode_account = ctx
        .journal_mut()
        .load_account_with_code(bytecode_address)?
        .data;

    let bytecode_account = bytecode_account.info.code.clone();
    Ok(bytecode_account.and_then(|bytecode| match bytecode {
        Bytecode::OwnableAccount(account)
            if is_execute_using_system_runtime(&account.owner_address) =>
        {
            Some(account)
        }
        _ => None,
    }))
}

/// Decode the `RuntimeExecutionOutcomeV1` in `return_data` and apply it to the EVM journal, see
/// [`apply_runtime_execution_outcome`].
pub(crate) fn process_runtime_execution_outcome<CTX: ContextTr>(
    target_address: &Address,
    ctx: &mut CTX,
    gas: &mut Gas,
    return_data: &mut Bytes,
    exit_code: &mut ExitCode,
    ownable_account_bytecode: Option<Arc<OwnableAccountBytecode>>,
    preloaded_slot_costs: Option<&[(U256, u64)]>,
) -> Result<(), ContextError<<CTX::Db as Database>::Error>> {
    // If we have a fatal exit code, execution halted/panicked, and output may be corrupted,
    // so we must not attempt to decode structured outcome bytes.
    if exit_code.is_fatal_exit_code() {
        return Ok(());
    }

    // Decode the entire envelope before applying any effects. Invalid lengths are rejected
    // against the encoded body before allocation and must halt the frame deterministically.
    let Ok((runtime_output, _)): Result<(RuntimeExecutionOutcomeV1, usize), _> =
        bincode::decode_from_bytes(return_data.clone(), bincode::config::legacy())
    else {
        warn!(
            ?exit_code,
            "revm: failed to decode structured runtime execution outcome, halting frame"
        );
        // A runtime trap (for example out of fuel) may leave no envelope. Preserve its
        // existing failure reason; only a successful runtime exit needs to become a halt.
        if exit_code.is_ok() {
            *exit_code = ExitCode::MalformedBuiltinParams;
        }
        *return_data = Bytes::new();
        return Ok(());
    };

    apply_runtime_execution_outcome(
        target_address,
        ctx,
        gas,
        return_data,
        exit_code,
        ownable_account_bytecode,
        preloaded_slot_costs,
        runtime_output,
    )
}

/// Apply the decoded `RuntimeExecutionOutcomeV1` to the EVM journal:
/// - replace `return_data` with the "user output"
/// - commit storage writes (only if the runtime exit code is ok)
/// - emit logs
/// - update ownable account metadata if present
///
/// This is effectively the bridge from system runtime semantics back into REVM journal writes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_runtime_execution_outcome<CTX: ContextTr>(
    target_address: &Address,
    ctx: &mut CTX,
    gas: &mut Gas,
    return_data: &mut Bytes,
    exit_code: &mut ExitCode,
    ownable_account_bytecode: Option<Arc<OwnableAccountBytecode>>,
    preloaded_slot_costs: Option<&[(U256, u64)]>,
    runtime_output: RuntimeExecutionOutcomeV1,
) -> Result<(), ContextError<<CTX::Db as Database>::Error>> {
    let RuntimeExecutionOutcomeV1 {
        exit_code: runtime_exit_code,
        output,
        storage,
        logs,
        new_metadata,
        touched_storage_slots,
        transfers,
    } = runtime_output;

    // Replace the raw runtime bytes with the contract-visible output.
    *return_data = output;

    if let (Some(preloaded_slot_costs), Some(touched_storage_slots)) =
        (preloaded_slot_costs, touched_storage_slots)
    {
        let touched_slots: BTreeSet<U256> = touched_storage_slots.into_iter().collect();

        let refunded_cost = preloaded_slot_costs
            .iter()
            .filter_map(|(slot, gas_cost)| (!touched_slots.contains(slot)).then_some(*gas_cost))
            .sum::<u64>();

        if refunded_cost > 0 {
            gas.erase_cost(refunded_cost);
        }
    }

    // Optimization: if the runtime reported a non-ok exit code, we intentionally skip writing
    // state changes into the journal (they would be rolled back anyway).
    if !runtime_exit_code.is_ok() {
        return Ok(());
    }

    // KNOWN LIMITATION (FLU-1160): these buffered writes are committed without charging the
    // EIP-2200 SSTORE dynamic cost or the new-slot state gas — the only storage gas paid on
    // this path is the SLOAD-priced preload in `execute_rwasm_frame` (see
    // `preloaded_slot_costs`), so system-runtime writes are cheaper than the equivalent EVM
    // SSTOREs. This is accepted behavior rather than an oversight:
    // - Only runtimes in `EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES` reach this path. They are
    //   maintained by the team, so the set of slots written per call is fixed and small
    //   (e.g. a handful of balance/allowance slots for the universal token), not
    //   attacker-controlled code.
    // - Gas pricing here is consensus-critical: repricing these writes would change gas
    //   semantics for already-deployed networks and therefore requires a coordinated
    //   network fork, which is not planned.
    // If write pricing is ever revisited, use the `SStoreResult` returned by `sstore` to
    // charge the EIP-2200 dynamic cost (mirroring `sstore_gas` in `syscall.rs`), crediting
    // the read cost already charged by the preloader for that slot.
    for (k, v) in storage.unwrap_or_default() {
        ctx.journal_mut().sstore(*target_address, k, v)?;
    }

    // KNOWN LIMITATION (FLU-1306): buffered logs do not pay the LOG base/topic/data gas
    // charged by the direct EMIT_LOG syscall. This underpricing is accepted to preserve
    // existing network execution. Adding charges can change transaction success, gas usage,
    // and resulting state; any repricing requires a coordinated network fork with the old
    // rules retained for historical replay. Preserve the current policy here.
    for JournalLog { topics, data } in logs {
        ctx.journal_mut().log(Log {
            address: *target_address,
            data: LogData::new_unchecked(topics, data),
        });
    }

    if let Some(new_metadata) = new_metadata {
        // Code-deposit gas is already charged by the EVM and Universal Token constructors
        // before they emit new_metadata. EVM charges canonical runtime bytecode; Universal
        // Token charges its metadata payload. Charging deposit here would charge it twice.
        // Safety: `new_metadata` should only be set by ownable accounts. If a non-ownable system
        // contract sets it, that indicates a severe invariant break; fail the frame
        // deterministically instead of panicking (with `panic = "abort"` a panic kills the node).
        let Some(owner_address) = ownable_account_bytecode.as_ref().map(|v| v.owner_address) else {
            warn!(
                ?target_address,
                "revm: new_metadata returned for a non-ownable account, halting frame"
            );
            *exit_code = ExitCode::UnknownError;
            return Ok(());
        };
        ctx.journal_mut().set_code(
            *target_address,
            Bytecode::new_ownable_account(owner_address, new_metadata),
        );
    }

    if let Some(transfers) = transfers {
        // KNOWN LIMITATION (FLU-1306): buffered native transfers do not pay CALL-style
        // account-access, value-transfer, or new-account gas. As with buffered logs above,
        // this underpricing is accepted for existing networks. Preserve these semantics
        // until repricing is explicitly activated by a coordinated network fork.
        // Make sure contract can't overspend its balance
        let balance_required = transfers.iter().fold(U256::ZERO, |result, (_, amount)| {
            result.saturating_add(*amount)
        });
        if balance_required == U256::MAX {
            *exit_code = ExitCode::IntegerOverflow;
            return Ok(());
        }
        let target_account = ctx.journal_mut().load_account(*target_address)?;
        if target_account.info.balance < balance_required {
            warn!(?target_account, ?balance_required, "Balance overspent detected, it should not happen, unless there is a bug in system contract");
            *exit_code = ExitCode::InsufficientBalance;
            return Ok(());
        }

        // Transfer funds from target address to recipients
        for (recipient, amount) in transfers {
            let transfer_error = ctx
                .journal_mut()
                .transfer(*target_address, recipient, amount)?;
            match transfer_error {
                Some(TransferError::OutOfFunds) => {
                    *exit_code = ExitCode::InsufficientBalance;
                    return Ok(());
                }
                Some(TransferError::OverflowPayment) => {
                    *exit_code = ExitCode::IntegerOverflow;
                    return Ok(());
                }
                Some(TransferError::CreateCollision) => {
                    *exit_code = ExitCode::CreateContractCollision;
                    return Ok(());
                }
                None => {}
            }
        }
    }

    Ok(())
}

/// Handle exit codes that are produced by the system runtime boundary.
///
/// For system runtime v2, the return data is a structured envelope that must be decoded and
/// committed into the journal. For non-system contracts we also ensure system exit codes are
/// not user-controllable. For every frame, a fatal exit code becomes a deterministic halt
/// before it reaches REVM.
fn process_execution_result<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    exit_code: i32,
    mut return_data: Bytes,
    preloaded_slot_costs: Option<Vec<(U256, u64)>>,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    let target_address = frame.interpreter.input.target_address();
    let mut exit_code = ExitCode::from(exit_code);

    let effective_bytecode_address = frame.interpreter.input.effective_bytecode_address();
    if is_execute_using_system_runtime(&effective_bytecode_address) {
        let ownable_account = get_ownable_account_mut::<CTX>(frame, ctx)?;
        process_runtime_execution_outcome(
            &target_address,
            ctx,
            &mut frame.interpreter.gas,
            &mut return_data,
            &mut exit_code,
            ownable_account,
            preloaded_slot_costs.as_deref(),
        )?;
    } else if exit_code == ExitCode::MissingStorageSlot {
        // Do not allow system exit codes to be surfaced by non-system runtime contracts.
        //
        // Note: we intentionally do not expose an API for user code to produce these; callers
        // will be punished for attempting it.
        exit_code = ExitCode::UnknownError;
    }

    // `UnexpectedFatalExecutionFailure` reports a guest trap (`unreachable`, a memory or stack
    // violation, ...) or a host fault whose output has already been discarded. The runtime has
    // evicted the trapped instance and `process_runtime_execution_outcome` skipped the envelope,
    // so the only thing left is to halt this frame deterministically and let the journal
    // checkpoint revert its effects. The code must never be forwarded as
    // `InstructionResult::FatalExternalError`: REVM reserves that result for context and
    // database errors and terminates the process on it, which would turn a sandboxed guest trap
    // into a node crash. This holds for system runtimes as much as for user contracts.
    if exit_code.is_fatal_exit_code() {
        exit_code = ExitCode::UnknownError;
    }

    Ok(process_halt(frame, ctx, inspector, exit_code, return_data))
}

/// Route an execution result:
/// - `exit_code <= 0` means "final halt code" (Ok/Revert/Panic/…).
/// - `exit_code > 0` means "call_id" for an interruption trampoline.
///
/// For interruptions, we decode invocation params from return bytes and delegate to the
/// host interruption executor.
pub(crate) fn process_exec_result<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    exit_code: i32,
    return_data: Bytes,
    preloaded_slot_costs: Option<Vec<(U256, u64)>>,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    // Final result (success/failure) path.
    if exit_code <= 0 {
        return process_execution_result(
            frame,
            ctx,
            inspector,
            exit_code,
            return_data,
            preloaded_slot_costs,
        );
    }

    // Interruption path: exit code is a call_id that identifies the saved context.
    let call_id = exit_code as u32;

    // Decode syscall invocation parameters from return data.
    //
    // Interruption params are produced by the trusted SDK and must always decode. If they don't,
    // drop the saved runtime and halt the frame deterministically instead of panicking: with
    // `panic = "abort"` a panic here would kill the node.
    let Some(syscall_params) = SyscallInvocationParams::decode(&return_data) else {
        warn!(
            call_id,
            return_data_len = return_data.len(),
            "revm: can't decode invocation params, halting frame"
        );
        default_runtime_executor().forget_runtime(call_id);
        return Ok(NextAction::error(
            ExitCode::UnknownError,
            frame.interpreter.gas,
        ));
    };

    interrupt(
        frame,
        ctx,
        inspector,
        call_id,
        syscall_params,
        preloaded_slot_costs,
        DefaultRuntimeExecutorMemoryReader {},
    )
}

/// Serve the request of a waiting runtime, whose bytes `mr` reads.
pub(crate) fn interrupt<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    call_id: u32,
    syscall_params: SyscallInvocationParams,
    preloaded_slot_costs: Option<Vec<(U256, u64)>>,
    mr: impl MemoryReaderTr,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    let gas = frame.interpreter.gas;
    let inputs = SystemInterruptionInputs {
        call_id,
        code_hash: syscall_params.code_hash,
        input: syscall_params.input,
        fuel_limit: syscall_params.fuel_limit,
        state: syscall_params.state,
        fuel16_ptr: syscall_params.fuel16_ptr,
        gas,
        preloaded_slot_costs,
    };

    execute_rwasm_interruption::<CTX, INSP>(frame, inspector, ctx, inputs, mr)
}

/// Convert an rWasm/runtime `ExitCode` + return bytes into a REVM `ExecutionResult`,
/// optionally emitting an inspector syscall event to keep EVM tracing consistent.
///
/// Note: EVM traces don't natively model "traps" (interruptions), so we only emit events
/// for STOP/RETURN/REVERT-compatible outcomes.
pub(crate) fn process_halt<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    exit_code: ExitCode,
    return_data: Bytes,
) -> NextAction {
    let result = instruction_result_from_exit_code(exit_code, return_data.is_empty());

    if let Some(inspector) = inspector {
        let evm_opcode = match result {
            InstructionResult::Stop => Some(opcode::STOP),
            InstructionResult::Return => Some(opcode::RETURN),
            return_revert!() => Some(opcode::REVERT),
            _ => {
                // We cannot reliably map other outcomes into a single EVM opcode for tracing.
                None
            }
        };

        if let Some(evm_opcode) = evm_opcode {
            inspect_syscall(frame, ctx, inspector, evm_opcode, []);
        }
    }

    NextAction::Return(ExecutionResult {
        result,
        output: return_data,
        gas: frame.interpreter.gas,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preload_out_of_fuel_preserves_the_original_gas_tracker() {
        let mut gas = Gas::new_with_regular_gas_and_reservoir(3_000, 500);
        assert!(gas.record_regular_cost(2_100));
        assert!(!gas.record_regular_cost(2_100));

        let NextAction::Return(result) = out_of_fuel_with_current_gas(&mut gas) else {
            panic!("out-of-fuel must return the current frame");
        };

        assert_eq!(
            result.result,
            instruction_result_from_exit_code(ExitCode::OutOfFuel, true)
        );
        assert_eq!(result.gas.limit(), 3_000);
        assert_eq!(result.gas.remaining(), 0);
        assert_eq!(result.gas.reservoir(), 500);
    }
}
