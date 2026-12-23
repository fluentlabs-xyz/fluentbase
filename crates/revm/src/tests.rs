use crate::{
    syscall::{execute_rwasm_interruption, MemoryReaderTr},
    NextAction, RwasmContext, RwasmFrame, RwasmSpecId,
};
use alloy_primitives::{address, bytes, StorageValue, B256};
use core::error::Error;
use fluentbase_evm::EthereumMetadata;
use fluentbase_sdk::{
    byteorder::{ByteOrder, LE},
    bytes::Buf,
    calc_create_metadata_address,
    syscall::{
        SYSCALL_ID_BLOCK_HASH, SYSCALL_ID_CODE_COPY, SYSCALL_ID_CODE_HASH,
        SYSCALL_ID_METADATA_COPY, SYSCALL_ID_METADATA_CREATE, SYSCALL_ID_METADATA_STORAGE_READ,
        SYSCALL_ID_METADATA_STORAGE_WRITE, SYSCALL_ID_METADATA_WRITE, SYSCALL_ID_STORAGE_WRITE,
    },
    Address, Bytes, PRECOMPILE_EVM_RUNTIME, PRECOMPILE_WASM_RUNTIME, STATE_MAIN, U256,
};
use revm::{
    bytecode::Bytecode,
    context::{BlockEnv, CfgEnv, ContextError, ContextTr, Host, JournalTr, TxEnv},
    database::{DBErrorMarker, InMemoryDB},
    inspector::NoOpInspector,
    interpreter::{Gas, InstructionResult},
    state::AccountInfo,
    Database,
};
use rwasm::TrapCode;
use std::{fmt, vec, vec::Vec};

/// Test-only memory reader that serves bytes from an in-memory buffer.
pub(crate) struct ForwardInputMemoryReader(Bytes);

impl MemoryReaderTr for ForwardInputMemoryReader {
    fn memory_read(&self, _call_id: u32, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        self.0
            .get(offset..offset + buffer.len())
            .ok_or(TrapCode::MemoryOutOfBounds)?
            .copy_to_slice(buffer);
        Ok(())
    }
}

mod runtime_upgrade_validation_tests {
    use super::*;
    use fluentbase_sdk::{
        compile_rwasm_maybe_system,
        syscall::{encode, SYSCALL_ID_UPGRADE_WASM_RUNTIME},
        PRECOMPILE_RUNTIME_UPGRADE,
    };
    use revm::handler::system_interruption::SystemInterruptionInputs;

    fn upgrade(
        ctx: &mut RwasmContext<InMemoryDB>,
        target: Address,
        binary: &[u8],
    ) -> InstructionResult {
        let mut input = Vec::new();
        encode::upgrade_runtime_into(&mut input, &target, binary);
        let mr = ForwardInputMemoryReader(input.into());
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.target_address = PRECOMPILE_RUNTIME_UPGRADE;
        frame.interpreter.gas = Gas::new(1_000_000);
        let inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_UPGRADE_WASM_RUNTIME,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(1_000_000),
            preloaded_slot_costs: None,
        };
        let action =
            execute_rwasm_interruption::<_, NoOpInspector>(&mut frame, None, ctx, inputs, mr)
                .unwrap();
        if let Some(outcome) = frame.interrupted_outcome {
            outcome.result.unwrap().result
        } else {
            action
                .into_interpreter_action()
                .instruction_result()
                .unwrap()
        }
    }

    #[test]
    fn system_runtime_upgrade_rejects_bad_hint_before_writing_code() {
        let target = PRECOMPILE_EVM_RUNTIME;
        let old_code = Bytecode::new_legacy(bytes!("00"));
        let mut db = InMemoryDB::default();
        db.insert_account_info(target, AccountInfo::default().with_code(old_code.clone()));
        let mut ctx = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        for hint in [
            b"invalid wasm".to_vec(),
            wat::parse_str(
                r#"(module
            (func $start unreachable) (start $start)
            (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            )
            .unwrap(),
        ] {
            // Bypass the contract compiler to exercise the host's independent admission gate.
            let binary = rwasm::RwasmModuleBuilder::default()
                .with_hint_section(&hint)
                .build()
                .serialize();
            assert_eq!(
                upgrade(&mut ctx, target, &binary),
                fluentbase_evm::types::instruction_result_from_exit_code(
                    fluentbase_sdk::ExitCode::MalformedBuiltinParams,
                    true
                )
            );
            assert!(
                !ctx.journaled_state.inner.state.contains_key(&target),
                "validation must precede journal writes"
            );
            assert_eq!(
                ctx.db().cache.accounts[&target].info.code.as_ref(),
                Some(&old_code)
            );
        }
    }

    #[test]
    fn system_runtime_upgrade_accepts_valid_hint() {
        let target = PRECOMPILE_EVM_RUNTIME;
        let mut ctx = RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        let wasm = wat::parse_str(
            r#"(module
            (memory (export "memory") 1)
            (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        )
        .unwrap();
        let binary = compile_rwasm_maybe_system(&target, &wasm)
            .unwrap()
            .rwasm_module
            .serialize();
        assert_eq!(upgrade(&mut ctx, target, &binary), InstructionResult::Stop);
        assert_eq!(
            ctx.journaled_state.inner.state[&target]
                .info
                .code
                .as_ref()
                .unwrap()
                .original_bytes()
                .as_ref(),
            &binary
        );
    }

    #[test]
    fn ordinary_runtime_upgrade_does_not_require_system_hint() {
        let target = Address::repeat_byte(0xee);
        let mut ctx = RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        let binary = rwasm::RwasmModule::empty().serialize();
        assert_eq!(upgrade(&mut ctx, target, &binary), InstructionResult::Stop);
        assert_eq!(
            ctx.journaled_state.inner.state[&target]
                .info
                .code
                .as_ref()
                .unwrap()
                .original_bytes()
                .as_ref(),
            &binary
        );
    }
}

#[cfg(test)]
mod metadata_storage_gas_tests {
    use super::*;
    use revm::{
        context::Cfg, handler::system_interruption::SystemInterruptionInputs, state::Account,
    };

    fn new_context(owner: Address, storage: Option<(U256, U256)>) -> RwasmContext<InMemoryDB> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(owner, AccountInfo::default());
        if let Some((slot, value)) = storage {
            db.insert_account_storage(owner, slot, value).unwrap();
        }
        let mut ctx = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        let transaction_id = ctx.journaled_state.inner.transaction_id;
        let mut account = Account::from(AccountInfo::default());
        account.transaction_id = transaction_id;
        ctx.journaled_state.inner.state.insert(owner, account);
        ctx
    }

    fn execute_metadata_storage(
        ctx: &mut RwasmContext<InMemoryDB>,
        owner: Address,
        code_hash: B256,
        input: Vec<u8>,
        gas_limit: u64,
        is_static: bool,
    ) -> (InstructionResult, Bytes, Gas, i64) {
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.account_owner = Some(owner);
        frame.interpreter.runtime_flag.is_static = is_static;
        frame.interpreter.gas = Gas::new(gas_limit);
        let mr = ForwardInputMemoryReader(input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(gas_limit),
            preloaded_slot_costs: None,
        };

        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            ctx,
            interruption_inputs,
            mr,
        )
        .unwrap();

        let refunded = frame.interpreter.gas.refunded();
        match frame.interrupted_outcome {
            Some(outcome) => {
                let result = outcome.result.expect("metadata storage returns an outcome");
                (result.result, result.output, result.gas, refunded)
            }
            None => {
                let result = result.into_interpreter_action();
                (
                    result.instruction_result().unwrap(),
                    Bytes::new(),
                    Gas::new(0),
                    refunded,
                )
            }
        }
    }

    fn slot_input(slot: U256) -> Vec<u8> {
        slot.to_le_bytes::<32>().to_vec()
    }

    fn write_input(slot: U256, value: U256) -> Vec<u8> {
        let mut input = vec![0u8; 64];
        input[0..32].copy_from_slice(&slot.to_le_bytes::<32>());
        input[32..64].copy_from_slice(&value.to_le_bytes::<32>());
        input
    }

    #[test]
    fn metadata_storage_read_charges_cold_then_warm_storage_cost() {
        let owner = address!("1111111111111111111111111111111111111111");
        let slot = U256::from(7);
        let value = U256::from(0xbeefu64);
        let mut ctx = new_context(owner, Some((slot, value)));

        let (cold_result, cold_output, cold_gas, _) = execute_metadata_storage(
            &mut ctx,
            owner,
            SYSCALL_ID_METADATA_STORAGE_READ,
            slot_input(slot),
            10_000_000,
            false,
        );
        let (warm_result, warm_output, warm_gas, _) = execute_metadata_storage(
            &mut ctx,
            owner,
            SYSCALL_ID_METADATA_STORAGE_READ,
            slot_input(slot),
            10_000_000,
            false,
        );

        assert_eq!(cold_result, InstructionResult::Return);
        assert_eq!(warm_result, InstructionResult::Return);
        assert_eq!(cold_output.as_ref(), value.to_le_bytes::<32>().as_slice());
        assert_eq!(warm_output, cold_output);
        assert_eq!(
            cold_gas.total_gas_spent(),
            ctx.cfg().gas_params().cold_storage_cost()
        );
        assert_eq!(
            warm_gas.total_gas_spent(),
            ctx.cfg().gas_params().warm_storage_read_cost()
        );
    }

    #[test]
    fn metadata_storage_write_charges_sstore_cost_and_records_refund() {
        let owner = address!("1111111111111111111111111111111111111111");
        let slot = U256::from(7);
        let old_value = U256::from(0xbeefu64);
        let mut ctx = new_context(owner, Some((slot, old_value)));

        let (result, _, gas, refunded) = execute_metadata_storage(
            &mut ctx,
            owner,
            SYSCALL_ID_METADATA_STORAGE_WRITE,
            write_input(slot, U256::ZERO),
            10_000_000,
            false,
        );

        assert_eq!(result, InstructionResult::Stop);
        assert_eq!(
            gas.total_gas_spent(),
            ctx.cfg().gas_params().sstore_static_gas()
                + ctx.cfg().gas_params().cold_storage_cost()
                + ctx.cfg().gas_params().sstore_reset_without_cold_load_cost()
        );
        assert_eq!(
            refunded,
            ctx.cfg().gas_params().sstore_clearing_slot_refund() as i64
        );
        assert_eq!(
            ctx.journal_mut().sload(owner, slot).unwrap().data,
            StorageValue::ZERO
        );
    }

    #[test]
    fn metadata_storage_write_oog_before_sstore_leaves_slot_unchanged() {
        let owner = address!("1111111111111111111111111111111111111111");
        let slot = U256::from(7);
        let old_value = U256::from(0xbeefu64);
        let mut ctx = new_context(owner, Some((slot, old_value)));
        let gas_limit = ctx.cfg().gas_params().call_stipend();

        let (result, _, _, _) = execute_metadata_storage(
            &mut ctx,
            owner,
            SYSCALL_ID_METADATA_STORAGE_WRITE,
            write_input(slot, U256::ZERO),
            gas_limit,
            false,
        );

        assert_eq!(result, InstructionResult::OutOfFuel);
        assert_eq!(
            ctx.journal_mut().sload(owner, slot).unwrap().data,
            old_value
        );
    }
}

#[cfg(test)]
mod code_copy_tests {
    use super::*;
    use revm::{
        context::journaled_state::account::JournaledAccountTr,
        handler::system_interruption::SystemInterruptionInputs,
    };

    /// Helper function to test code_copy syscall
    /// Returns (output_data, gas_used)
    fn test_code_copy_helper(
        bytecode: Bytes,
        code_offset: u64,
        code_length: u64,
        initial_gas: u64,
    ) -> (Bytes, u64) {
        // === Setup: Initialize context and database ===
        let db = InMemoryDB::default();
        let mut ctx: RwasmContext<InMemoryDB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();

        let mut frame = RwasmFrame::default();

        // === Setup: Create target account with known bytecode ===
        let target_address = Address::from([0x42; 20]);

        {
            let mut account = ctx
                .journal_mut()
                .load_account_with_code_mut(target_address)
                .unwrap();
            account.set_code_and_hash_slow(Bytecode::new_raw(bytecode.clone()));
            account.set_balance(U256::ONE); // Non-empty account
        }

        // === Prepare syscall input ===
        let mut syscall_input = vec![0u8; 20 + 8 + 8];
        syscall_input[0..20].copy_from_slice(target_address.as_slice());
        syscall_input[20..28].copy_from_slice(&code_offset.to_le_bytes());
        syscall_input[28..36].copy_from_slice(&code_length.to_le_bytes());
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_CODE_COPY,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(initial_gas),
            preloaded_slot_costs: None,
        };

        // === Execute: Call the syscall ===
        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        );

        assert!(
            result.is_ok(),
            "Syscall execution failed: {:?}",
            result.err()
        );

        // === Extract results ===
        let returned_data = frame.interrupted_outcome.as_ref().unwrap();
        let output_data = returned_data.result.as_ref().unwrap().output.clone();

        // Get gas_used from the interruption result directly.
        let gas_used = returned_data.result.as_ref().unwrap().gas.total_gas_spent();

        (output_data, gas_used)
    }

    fn expected_gas(length: usize, is_cold: bool) -> u64 {
        // Base cost depends on warm/cold access.
        // After EIP-2929 (BERLIN fork):
        // - Cold access: 2600 gas (first access to account)
        // - Warm access: 100 gas (subsequent accesses)
        let base_gas = if is_cold {
            2600 // COLD_ACCOUNT_ACCESS_COST
        } else {
            100 // WARM_STORAGE_READ_COST
        };

        // Copy cost: 3 gas per 32-byte word.
        // Formula: 3 * ceil(length / 32)
        let words = length.div_ceil(32); // ceil(length / 32)
        let copy_gas = words as u64 * 3;

        base_gas + copy_gas
    }

    #[test]
    fn test_code_copy_basic_slice() {
        // Test: Basic slice from middle of bytecode.
        let bytecode = Bytes::from(vec![
            0x60, 0x80, 0x60, 0x40, 0x52, 0x33, 0x90, 0x81, 0x01, 0x02,
        ]); // 10 bytes

        let (output, gas) = test_code_copy_helper(bytecode.clone(), 3, 4, 10_000_000);

        assert_eq!(output.len(), 4, "Should return 4 bytes");
        assert_eq!(
            &output[..],
            &bytecode[3..7],
            "Should return bytes at offset 3-6"
        );
        assert_eq!(gas, expected_gas(4, false));
    }

    #[test]
    fn test_code_copy_request_more_than_available() {
        // Test: Request more bytes than available (no padding in Wasm)
        let bytecode = Bytes::from(vec![0xAA, 0xBB, 0xCC]); // Only 3 bytes

        let (output, gas) = test_code_copy_helper(bytecode.clone(), 1, 10, 10_000_000);

        assert_eq!(output.len(), 10, "Should return only 2 available bytes");
        assert_eq!(
            &output[..],
            &[0xBB, 0xCC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(gas, expected_gas(10, false));
    }

    #[test]
    fn test_code_copy_offset_beyond_bytecode() {
        // Test: Offset completely beyond bytecode length.
        let bytecode = Bytes::from(vec![0xAA, 0xBB, 0xCC]); // 3 bytes

        let (output, gas) = test_code_copy_helper(bytecode.clone(), 100, 5, 10_000_000);
        // Should return empty bytes.
        assert_eq!(
            output.len(),
            5,
            "Should return empty bytes when offset > bytecode.len()"
        );
        assert_eq!(gas, expected_gas(5, false));
    }

    #[test]
    fn test_code_copy_empty_bytecode() {
        // Test: Copy from account with empty/no bytecode.
        let bytecode = Bytes::new();

        let (output, gas) = test_code_copy_helper(bytecode.clone(), 0, 10, 10_000_000);

        assert_eq!(
            output.len(),
            10,
            "Should return empty bytes for empty bytecode"
        );
        assert_eq!(
            &output[..],
            &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );

        assert_eq!(gas, expected_gas(10, false));
    }

    #[test]
    fn test_code_copy_gas_calculation() {
        // Test: Verify gas is calculated correctly according to EVM rules.
        let bytecode = Bytes::from(vec![0xFF; 200]); // 100 bytes

        let (output, gas) = test_code_copy_helper(bytecode.clone(), 0, 200, 10_000_000);

        assert_eq!(output.len(), 200);
        assert_eq!(output[..], bytecode);
        assert_eq!(gas, expected_gas(200, false));
    }
}

#[cfg(test)]
mod code_hash_tests {
    use super::*;
    use fluentbase_sdk::syscall::SYSCALL_ID_CODE_SIZE;
    use revm::handler::system_interruption::SystemInterruptionInputs;

    fn execute_syscall(
        ctx: &mut RwasmContext<InMemoryDB>,
        frame: &mut RwasmFrame,
        code_hash: B256,
        input: Bytes,
    ) -> Bytes {
        let mr = ForwardInputMemoryReader(input);
        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };

        execute_rwasm_interruption::<_, NoOpInspector>(frame, None, ctx, interruption_inputs, mr)
            .expect("syscall should execute");

        frame
            .interrupted_outcome
            .as_ref()
            .expect("syscall should produce an outcome")
            .result
            .as_ref()
            .expect("syscall should return a result")
            .output
            .clone()
    }

    fn code_hash_input(address: Address) -> Bytes {
        address.as_slice().to_vec().into()
    }

    fn code_copy_input(address: Address) -> Bytes {
        let mut input = vec![0u8; 20 + 8 + 8];
        input[0..20].copy_from_slice(address.as_slice());
        input[20..28].copy_from_slice(&0u64.to_le_bytes());
        input[28..36].copy_from_slice(&1u64.to_le_bytes());
        input.into()
    }

    #[test]
    fn malformed_analyzed_metadata_uses_empty_code_fallbacks() {
        let target = Address::from([0x43; 20]);
        let metadata = EthereumMetadata::new_analyzed(bytes!("00"))
            .write_to_bytes()
            .slice(..32);
        let account_bytecode = Bytecode::new_ownable_account(PRECOMPILE_EVM_RUNTIME, metadata);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            target,
            AccountInfo {
                nonce: 1,
                code_hash: account_bytecode.hash_slow(),
                code: Some(account_bytecode),
                ..Default::default()
            },
        );
        let mut ctx = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        let mut frame = RwasmFrame::default();

        for (syscall, input, expected) in [
            (
                SYSCALL_ID_CODE_SIZE,
                code_hash_input(target),
                Bytes::from(vec![0; 32]),
            ),
            (
                SYSCALL_ID_CODE_HASH,
                code_hash_input(target),
                Bytes::copy_from_slice(revm::primitives::KECCAK_EMPTY.as_slice()),
            ),
            (
                SYSCALL_ID_CODE_COPY,
                code_copy_input(target),
                Bytes::from(vec![0]),
            ),
        ] {
            assert_eq!(
                execute_syscall(&mut ctx, &mut frame, syscall, input),
                expected
            );
        }
    }

    #[test]
    fn code_queries_do_not_depend_on_the_stored_jump_table_and_padding() {
        // JUMPDEST, PUSH32 with one byte of its data
        let code = bytes!("5b7f5b");
        let metadata = EthereumMetadata::new_analyzed(code.clone()).write_to_bytes();
        // the table is the last byte, after its length and the padding
        let table_len_at = metadata.len() - 9;
        let mut false_marks = metadata.to_vec();
        *false_marks.last_mut().unwrap() = 0xff;
        let mut false_padding = metadata.to_vec();
        false_padding[table_len_at - 32..table_len_at].fill(0x5b);
        let mut long_table = metadata.to_vec();
        long_table[table_len_at] = 3;
        long_table.extend([0xff; 2]);

        for metadata in [metadata.to_vec(), false_marks, false_padding, long_table] {
            let target = Address::from([0x44; 20]);
            let account_bytecode =
                Bytecode::new_ownable_account(PRECOMPILE_EVM_RUNTIME, metadata.into());
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                target,
                AccountInfo {
                    nonce: 1,
                    code_hash: account_bytecode.hash_slow(),
                    code: Some(account_bytecode),
                    ..Default::default()
                },
            );
            let mut ctx = RwasmContext::new(db, RwasmSpecId::PRAGUE);
            let mut frame = RwasmFrame::default();
            let mut copy = code_copy_input(target).to_vec();
            copy[28..36].copy_from_slice(&5u64.to_le_bytes());
            for (syscall, input, expected) in [
                (
                    SYSCALL_ID_CODE_SIZE,
                    code_hash_input(target),
                    Bytes::copy_from_slice(&U256::from(3).to_le_bytes::<32>()),
                ),
                (
                    SYSCALL_ID_CODE_HASH,
                    code_hash_input(target),
                    Bytes::copy_from_slice(revm::primitives::keccak256(&code).as_slice()),
                ),
                (SYSCALL_ID_CODE_COPY, copy.into(), bytes!("5b7f5b0000")),
            ] {
                assert_eq!(
                    execute_syscall(&mut ctx, &mut frame, syscall, input),
                    expected
                );
            }
        }
    }

    #[test]
    fn test_code_hash_delegated_evm_contract_is_stable_across_cold_and_warm_access() {
        let target = Address::from([0x42; 20]);
        let evm_bytecode = bytes!("6080604052600055");
        let metadata = EthereumMetadata::new_legacy(evm_bytecode.clone()).write_to_bytes();
        let account_bytecode =
            Bytecode::new_ownable_account(PRECOMPILE_EVM_RUNTIME, metadata.clone());
        let wrapper_hash = account_bytecode.hash_slow();
        let expected_hash = EthereumMetadata::read_from_bytes(&metadata)
            .expect("metadata should decode")
            .code_hash();

        assert_ne!(
            wrapper_hash, expected_hash,
            "test must distinguish wrapper bytecode hash from EVM-visible hash"
        );

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            target,
            AccountInfo {
                balance: U256::ONE,
                nonce: 1,
                code_hash: wrapper_hash,
                code: Some(account_bytecode),
                ..Default::default()
            },
        );

        let mut ctx: RwasmContext<InMemoryDB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        let mut frame = RwasmFrame::default();

        let cold_hash = execute_syscall(
            &mut ctx,
            &mut frame,
            SYSCALL_ID_CODE_HASH,
            code_hash_input(target),
        );
        assert_eq!(cold_hash.as_ref(), expected_hash.as_slice());

        let _ = execute_syscall(
            &mut ctx,
            &mut frame,
            SYSCALL_ID_CODE_COPY,
            code_copy_input(target),
        );
        let warm_hash = execute_syscall(
            &mut ctx,
            &mut frame,
            SYSCALL_ID_CODE_HASH,
            code_hash_input(target),
        );

        assert_eq!(warm_hash.as_ref(), expected_hash.as_slice());
        assert_eq!(cold_hash, warm_hash);
    }
}

#[cfg(test)]
mod metadata_write_tests {
    use super::*;
    use revm::{
        context::journaled_state::account::JournaledAccountTr,
        handler::system_interruption::SystemInterruptionInputs,
    };

    #[test]
    fn test_metadata_write_truncates_existing_data() {
        // === Setup: Initialize context and database ===
        let db = InMemoryDB::default();
        let mut ctx: RwasmContext<InMemoryDB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();

        // === Setup: Create frame with owner address ===
        let owner_address = PRECOMPILE_WASM_RUNTIME;
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.account_owner = Some(owner_address);

        // === Step 1: Create an account with initial metadata ===
        let test_address = Address::from_slice(&[0x42; 20]);
        let initial_metadata = Bytes::from(&[0xFF; 100]);

        let _ = ctx.journal_mut().load_account(test_address);

        // Pre-create the ownable account with initial metadata.
        ctx.journal_mut().set_code(
            test_address,
            Bytecode::new_ownable_account(owner_address, initial_metadata.clone()),
        );

        let new_data = vec![0x11, 0x22, 0x33, 0x44];
        let offset = 2u32;

        // Prepare syscall input: address (20 bytes) + offset (4 bytes) + data.
        let mut syscall_input = Vec::new();
        syscall_input.extend_from_slice(&test_address.0[..]);
        syscall_input.extend_from_slice(&offset.to_le_bytes());
        syscall_input.extend_from_slice(&new_data);
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_METADATA_WRITE,
            input: 0..mr.0.len(),
            state: STATE_MAIN,
            fuel_limit: 1_000_000,
            gas: Gas::new(1_000_000),
            preloaded_slot_costs: None,
            fuel16_ptr: 0,
        };

        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        );

        assert!(
            result.is_ok(),
            "Syscall execution failed: {:?}",
            result.err()
        );

        let acc = ctx
            .journal_mut()
            .load_account_with_code(test_address)
            .unwrap();
        match &acc.info.code {
            Some(Bytecode::OwnableAccount(ownable)) => {
                assert_eq!(ownable.metadata[..], new_data);
            }
            _ => panic!("Expected OwnableAccount bytecode"),
        }
    }

    #[test]
    fn test_metadata_create() {
        // === Setup: Initialize context and database ===
        let db = InMemoryDB::default();
        let mut ctx: RwasmContext<InMemoryDB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();

        // === Setup: Create frame with owner address ===
        let owner_address = PRECOMPILE_WASM_RUNTIME;
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.account_owner = Some(owner_address);

        // === Prepare: Calculate derived address and ensure it's not empty ===
        let salt = U256::from(123456789u64);
        let metadata = Bytes::from(vec![0x01, 0x02, 0x03]);

        let derived_address = calc_create_metadata_address(&owner_address, &salt);

        // Preload the account to avoid empty account check.
        // (In a real scenario, this would be done by previous transactions)
        {
            let mut account = ctx
                .journal_mut()
                .load_account_with_code_mut(derived_address)
                .unwrap();
            account.set_balance(U256::ONE);
        }

        // === Execute: Prepare syscall input (salt + metadata) ===
        let mut syscall_input = Vec::with_capacity(32 + metadata.len());
        syscall_input.extend_from_slice(&salt.to_be_bytes::<32>());
        syscall_input.extend_from_slice(&metadata);
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_METADATA_CREATE,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            gas: Gas::new(1_000_000), // Sufficient gas for the operation
            preloaded_slot_costs: None,
            fuel16_ptr: 0,
        };

        // === Execute: Call the syscall ===
        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        );

        assert!(
            result.is_ok(),
            "Syscall execution failed: {:?}",
            result.err()
        );
        assert!(
            matches!(result.unwrap(), NextAction::InterruptionResult),
            "Expected InterruptionResult"
        );

        // === Verify: Check the created account ===
        let created_account = ctx
            .journal_mut()
            .load_account_with_code(derived_address)
            .expect("Failed to load created account");

        match &created_account.info.code {
            Some(Bytecode::OwnableAccount(ownable)) => {
                assert_eq!(
                    ownable.owner_address, owner_address,
                    "Owner address mismatch"
                );
                assert_eq!(ownable.metadata, metadata, "Metadata mismatch");
            }
            other => panic!("Expected OwnableAccount bytecode, got {:?}", other),
        }
    }
}

#[cfg(test)]
mod block_hash_tests {
    use super::*;
    use revm::handler::system_interruption::SystemInterruptionInputs;

    #[derive(Debug, Clone)]
    pub(super) struct MockDbError(pub String);

    impl fmt::Display for MockDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }

    impl Error for MockDbError {}
    impl DBErrorMarker for MockDbError {}

    struct FailingMockDatabase;

    impl Database for FailingMockDatabase {
        type Error = MockDbError;

        fn basic(&mut self, _address: Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(None)
        }

        fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
            Ok(Bytecode::default())
        }

        fn storage(
            &mut self,
            _address: Address,
            _index: U256,
        ) -> Result<StorageValue, Self::Error> {
            Ok(StorageValue::default())
        }

        fn block_hash(&mut self, _number: u64) -> Result<B256, Self::Error> {
            Err(MockDbError("Database I/O error".to_string()))
        }
    }

    /// Helper function to test block_hash syscall
    fn test_block_hash_helper<DB: Database>(
        db: DB,
        current_block: u64,
        requested_block: u64,
    ) -> Result<Bytes, ContextError<DB::Error>> {
        let mut ctx: RwasmContext<DB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        ctx.block.number = U256::from(current_block);

        let mut frame = RwasmFrame::default();

        let mut syscall_input = vec![0u8; 8];
        syscall_input[0..8].copy_from_slice(&requested_block.to_le_bytes());
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_BLOCK_HASH,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };

        execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        )?;

        Ok(frame
            .interrupted_outcome
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .output
            .clone())
    }

    #[test]
    fn test_block_hash_database_error_is_propagated() {
        // This test verifies that database errors are propagated through execute_rwasm_interruption.
        // Instead of being silently converted to zero hash.

        let db = FailingMockDatabase;
        let mut ctx: RwasmContext<FailingMockDatabase> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        ctx.block.number = U256::from(1000);

        let mut frame = RwasmFrame::default();

        // Request a valid block (within the last 256 blocks)
        let requested_block: u64 = 900;
        let mut syscall_input = vec![0u8; 8];
        syscall_input[0..8].copy_from_slice(&requested_block.to_le_bytes());
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_BLOCK_HASH,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };

        // Execute the syscall - should return Err, not Ok.
        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        );

        // Assert that database error was propagated.
        assert!(
            result.is_err(),
            "Database error must be propagated, not hidden"
        );
        println!("result: {:?}", result);
    }

    #[test]
    fn test_block_hash_database_error_propagation() {
        let db = FailingMockDatabase;
        let result = test_block_hash_helper(db, 1000, 900);

        assert!(
            result.is_err(),
            "Expected database error to be propagated, but got Ok"
        );

        let error_msg = format!("{:?}", result.unwrap_err());
        assert!(
            error_msg.contains("Database I/O error") || error_msg.contains("MockDbError"),
            "Error should contain database error message, got: {}",
            error_msg
        );
    }

    #[test]
    fn test_block_hash_out_of_range_returns_zero() {
        let db = InMemoryDB::default();
        let output =
            test_block_hash_helper(db, 1000, 1001).expect("Should succeed for out of range block");

        assert_eq!(output.len(), 32, "Should return 32 bytes");
        assert_eq!(
            &output[..],
            B256::ZERO.as_slice(),
            "Should return zero hash for future block"
        );
    }

    #[test]
    fn test_block_hash_too_old_returns_zero() {
        let db = InMemoryDB::default();
        let output =
            test_block_hash_helper(db, 1000, 743).expect("Should succeed for too old block");

        assert_eq!(
            &output[..],
            B256::ZERO.as_slice(),
            "Should return zero hash for block older than 256"
        );
    }

    #[test]
    fn test_metadata_copy_out_of_bounds() {
        let mut ctx: RwasmContext<InMemoryDB> =
            RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.account_owner = Some(Address::ZERO);

        const ADDRESS: Address = address!("1111111111111111111111111111111111111111");
        _ = ctx.load_account_delegated(ADDRESS).unwrap();
        ctx.journal_mut().set_code(
            ADDRESS,
            Bytecode::new_ownable_account(Address::ZERO, bytes!("112233445566")),
        );

        let mut syscall_input = vec![0u8; 28];
        syscall_input[0..20].copy_from_slice(ADDRESS.as_slice());
        LE::write_u32(&mut syscall_input[20..24], 100); // offset
        LE::write_u32(&mut syscall_input[24..28], 0); // length
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_METADATA_COPY,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };
        execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        )
        .unwrap();
        let output = frame
            .interrupted_outcome
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .output
            .clone();
        assert_eq!(output, Bytes::new());
    }

    #[test]
    fn test_metadata_write_static_context() {
        let mut ctx: RwasmContext<InMemoryDB> =
            RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.account_owner = Some(Address::ZERO);
        frame.interpreter.runtime_flag.is_static = true;

        const ADDRESS: Address = address!("1111111111111111111111111111111111111111");
        _ = ctx.load_account_delegated(ADDRESS).unwrap();

        let mut syscall_input = vec![0u8; 24];
        syscall_input[0..20].copy_from_slice(ADDRESS.as_slice());
        LE::write_u32(&mut syscall_input[20..24], 0); // _offset
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_METADATA_WRITE,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };
        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        )
        .unwrap();
        assert_eq!(
            result
                .into_interpreter_action()
                .instruction_result()
                .unwrap(),
            InstructionResult::StateChangeDuringStaticCall
        );
    }
}

#[cfg(test)]
mod storage_inspector_tests {
    use super::*;
    use revm::{
        bytecode::opcode,
        context::JournalEntry,
        handler::system_interruption::SystemInterruptionInputs,
        interpreter::{interpreter_types::Jumps, Interpreter},
        state::{Account, EvmStorageSlot},
        Inspector,
    };

    struct StorageWriteInspector {
        target: Address,
        slot: U256,
        step_value: Option<U256>,
        step_end_value: Option<U256>,
    }

    impl StorageWriteInspector {
        fn read_cached_present_value(&self, context: &RwasmContext<InMemoryDB>) -> Option<U256> {
            context
                .journaled_state
                .inner
                .state
                .get(&self.target)
                .and_then(|account| account.storage.get(&self.slot))
                .map(|slot| slot.present_value)
        }
    }

    impl Inspector<RwasmContext<InMemoryDB>> for StorageWriteInspector {
        fn step(&mut self, interp: &mut Interpreter, context: &mut RwasmContext<InMemoryDB>) {
            if interp.bytecode.opcode() != opcode::SSTORE {
                return;
            }
            self.step_value = self.read_cached_present_value(context);
        }

        fn step_end(&mut self, interp: &mut Interpreter, context: &mut RwasmContext<InMemoryDB>) {
            if interp.bytecode.opcode() != opcode::SSTORE {
                return;
            }
            self.step_end_value = self.read_cached_present_value(context);
            let Some(JournalEntry::StorageChanged {
                address,
                key,
                had_value,
            }) = context.journal_ref().inner.journal.last()
            else {
                panic!("SSTORE step_end must see the storage journal entry");
            };
            let present_value =
                context.journal_ref().inner.state[address].storage[key].present_value();
            assert_eq!(*address, self.target);
            assert_eq!(*key, self.slot);
            assert_eq!(Some(*had_value), self.step_value);
            assert_eq!(Some(present_value), self.step_end_value);
        }
    }

    #[test]
    fn storage_write_syscall_inspector_sees_non_zero_prestate_before_zeroing_slot() {
        let target = address!("1111111111111111111111111111111111111111");
        let slot = U256::from(7);
        let old_value = U256::from(0xbeefu64);
        let new_value = U256::ZERO;

        let mut db = InMemoryDB::default();
        db.insert_account_info(target, AccountInfo::default());
        db.insert_account_storage(target, slot, old_value).unwrap();

        let mut ctx: RwasmContext<InMemoryDB> = RwasmContext::new(db, RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        let transaction_id = ctx.journaled_state.inner.transaction_id;
        let mut account = Account::from(AccountInfo::default());
        account.transaction_id = transaction_id;
        account
            .storage
            .insert(slot, EvmStorageSlot::new(old_value, transaction_id));
        ctx.journaled_state.inner.state.insert(target, account);

        let mut frame = RwasmFrame::default();
        frame.interpreter.input.target_address = target;
        frame.interpreter.gas = Gas::new(10_000_000);

        let mut syscall_input = vec![0u8; 64];
        syscall_input[0..32].copy_from_slice(&slot.to_le_bytes::<32>());
        syscall_input[32..64].copy_from_slice(&new_value.to_le_bytes::<32>());
        let mr = ForwardInputMemoryReader(syscall_input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash: SYSCALL_ID_STORAGE_WRITE,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(10_000_000),
            preloaded_slot_costs: None,
        };

        let mut inspector = StorageWriteInspector {
            target,
            slot,
            step_value: None,
            step_end_value: None,
        };
        execute_rwasm_interruption(
            &mut frame,
            Some(&mut inspector),
            &mut ctx,
            interruption_inputs,
            mr,
        )
        .unwrap();

        assert_eq!(inspector.step_value, Some(old_value));
        assert_eq!(inspector.step_end_value, Some(new_value));
    }
}

/// Regression tests for the rWASM↔REVM resume boundary: host-side invariant violations must
/// resolve into deterministic transaction halts, never panics (the release profile is
/// `panic = "abort"`, so a panic on this path kills the node).
#[cfg(test)]
mod resume_boundary_tests {
    use super::*;
    use crate::executor::{
        execute_rwasm_resume, process_exec_result, process_runtime_execution_outcome,
    };
    use fluentbase_sdk::{system::RuntimeExecutionOutcomeV1, ExitCode};
    use revm::handler::system_interruption::{SystemInterruptionInputs, SystemInterruptionOutcome};

    fn new_context() -> RwasmContext<InMemoryDB> {
        let mut ctx = RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        ctx
    }

    #[test]
    fn malformed_interruption_params_halt_instead_of_panicking() {
        let mut ctx = new_context();
        let mut frame = RwasmFrame::default();
        frame.interpreter.gas = Gas::new(100_000);

        // A positive exit code marks an interruption whose invocation params must decode from
        // return data; feed undecodable garbage and expect a clean deterministic halt.
        let next_action = process_exec_result::<_, NoOpInspector>(
            &mut frame,
            &mut ctx,
            None,
            5,
            bytes!("deadbeef"),
            None,
        )
        .unwrap();

        match next_action {
            NextAction::Return(result) => {
                assert_eq!(result.result, InstructionResult::UnknownError);
            }
            _ => panic!("expected a returned halt"),
        }
    }

    #[test]
    fn system_runtime_fatal_exit_halts_instead_of_surfacing_fatal_external_error() {
        let mut ctx = new_context();
        let mut frame = RwasmFrame::default();
        frame.interpreter.gas = Gas::new(100_000);
        // A system runtime that traps reports `UnexpectedFatalExecutionFailure` without an
        // envelope. The frame must halt like any other failure: forwarding the code as
        // `FatalExternalError` makes REVM terminate the process.
        frame.interpreter.input.target_address = PRECOMPILE_EVM_RUNTIME;

        let next_action = process_exec_result::<_, NoOpInspector>(
            &mut frame,
            &mut ctx,
            None,
            ExitCode::UnexpectedFatalExecutionFailure.into_i32(),
            Bytes::new(),
            None,
        )
        .unwrap();

        match next_action {
            NextAction::Return(result) => {
                assert_eq!(result.result, InstructionResult::UnknownError);
            }
            _ => panic!("expected a returned halt"),
        }
    }

    #[test]
    fn missing_resume_result_halts_instead_of_panicking() {
        let mut ctx = new_context();
        let mut frame = RwasmFrame::default();
        frame.interpreter.gas = Gas::new(100_000);

        // The interruption handler must fill `result` before resume; simulate the broken
        // ordering where it did not.
        let outcome = SystemInterruptionOutcome {
            inputs: SystemInterruptionInputs {
                call_id: 7,
                code_hash: B256::ZERO,
                input: 0..0,
                fuel_limit: 0,
                state: STATE_MAIN,
                fuel16_ptr: 0,
                gas: Gas::new(0),
                preloaded_slot_costs: None,
            },
            result: None,
            halted_frame: false,
        };

        let next_action =
            execute_rwasm_resume::<_, NoOpInspector>(&mut frame, &mut ctx, outcome, None).unwrap();

        match next_action {
            NextAction::Return(result) => {
                assert_eq!(result.result, InstructionResult::UnknownError);
            }
            _ => panic!("expected a returned halt"),
        }
    }

    #[test]
    fn new_metadata_without_ownable_account_fails_frame_instead_of_panicking() {
        let mut ctx = new_context();
        let target = address!("2222222222222222222222222222222222222222");
        let mut gas = Gas::new(100_000);
        let mut exit_code = ExitCode::Ok;

        // A structured outcome carrying `new_metadata` while the executing account is not an
        // ownable account is a severe invariant break; it must fail the frame, not the node.
        let outcome = RuntimeExecutionOutcomeV1 {
            exit_code: ExitCode::Ok,
            output: Bytes::new(),
            storage: None,
            logs: vec![],
            new_metadata: Some(bytes!("1234")),
            touched_storage_slots: None,
            transfers: None,
        };
        let mut return_data: Bytes = outcome.encode().into();

        process_runtime_execution_outcome(
            &target,
            &mut ctx,
            &mut gas,
            &mut return_data,
            &mut exit_code,
            None,
            None,
        )
        .unwrap();

        assert_eq!(exit_code, ExitCode::UnknownError);
    }

    #[test]
    fn malformed_runtime_outcome_halts_before_applying_effects() {
        use fluentbase_sdk::system::JournalLog;

        let mut ctx = new_context();
        let target = Address::repeat_byte(0x22);
        let mut gas = Gas::new(100_000);
        let mut exit_code = ExitCode::Ok;
        let outcome = RuntimeExecutionOutcomeV1 {
            output: bytes!("112233"),
            storage: Some([(U256::from(1), U256::from(2))].into()),
            logs: vec![JournalLog {
                topics: vec![B256::repeat_byte(3)],
                data: bytes!("445566"),
            }],
            new_metadata: Some(bytes!("778899")),
            touched_storage_slots: Some(vec![U256::from(1)]),
            ..Default::default()
        };
        let mut encoded = outcome.encode();
        let transfers_offset = encoded.len() - 4;
        encoded[transfers_offset..].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut return_data: Bytes = encoded.into();

        process_runtime_execution_outcome(
            &target,
            &mut ctx,
            &mut gas,
            &mut return_data,
            &mut exit_code,
            None,
            Some(&[(U256::from(9), 2_100)]),
        )
        .unwrap();

        assert_eq!(exit_code, ExitCode::MalformedBuiltinParams);
        assert!(return_data.is_empty());
        assert!(ctx.journaled_state.inner.state.is_empty());
        assert!(ctx.journaled_state.inner.logs.is_empty());
        assert_eq!(gas.remaining(), 100_000);
    }

    #[test]
    fn overflowing_runtime_log_count_halts_without_panicking() {
        let mut ctx = new_context();
        let mut frame = RwasmFrame::default();
        frame.interpreter.gas = Gas::new(100_000);
        frame.interpreter.input.target_address = PRECOMPILE_EVM_RUNTIME;
        let mut encoded = RuntimeExecutionOutcomeV1::default().encode();
        encoded[16..24].copy_from_slice(&u64::MAX.to_le_bytes());

        let next_action = process_exec_result::<_, NoOpInspector>(
            &mut frame,
            &mut ctx,
            None,
            ExitCode::Ok.into_i32(),
            encoded.into(),
            None,
        )
        .unwrap();

        let NextAction::Return(result) = next_action else {
            panic!("expected a returned halt");
        };
        assert_eq!(result.result, InstructionResult::MalformedBuiltinParams);
        assert!(result.output.is_empty());
    }

    #[test]
    fn malformed_runtime_outcome_preserves_existing_failure_reason() {
        for original_exit in [ExitCode::OutOfFuel, ExitCode::Panic, ExitCode::UnknownError] {
            let mut ctx = new_context();
            let mut gas = Gas::new(100_000);
            let mut exit_code = original_exit;
            let mut return_data = bytes!("deadbeef");

            process_runtime_execution_outcome(
                &Address::ZERO,
                &mut ctx,
                &mut gas,
                &mut return_data,
                &mut exit_code,
                None,
                None,
            )
            .unwrap();

            assert_eq!(exit_code, original_exit);
            assert!(return_data.is_empty());
            assert_eq!(gas.remaining(), 100_000);
        }
    }
}

/// EIP-8037 state gas on the syscalls that create state: SSTORE (contract and metadata storage)
/// and SELFDESTRUCT. Each case runs the same syscall under Osaka, where EIP-8037 is inert, and
/// under Amsterdam, and checks the charge against the canonical `GasParams` formulas the EVM
/// interpreter applies to the same transition: Amsterdam reprices the regular terms and adds a
/// state-gas term, and both have to match.
#[cfg(test)]
mod eip8037_state_gas_tests {
    use super::*;
    use fluentbase_sdk::syscall::SYSCALL_ID_DESTROY_ACCOUNT;
    use revm::{
        context::Cfg, handler::system_interruption::SystemInterruptionInputs,
        interpreter::SStoreResult,
    };

    const OWNER: Address = address!("1111111111111111111111111111111111111111");
    const BENEFICIARY: Address = address!("2222222222222222222222222222222222222222");
    const SLOT: U256 = U256::from_limbs([7, 0, 0, 0]);
    const GAS_LIMIT: u64 = 10_000_000;
    const SPECS: [RwasmSpecId; 2] = [RwasmSpecId::OSAKA, RwasmSpecId::AMSTERDAM];

    /// A context at `spec` whose `OWNER` holds `balance`, with `storage` preset on it and an
    /// optional pre-existing `BENEFICIARY`.
    fn new_context(
        spec: RwasmSpecId,
        balance: U256,
        storage: Option<(U256, U256)>,
        beneficiary_exists: bool,
    ) -> RwasmContext<InMemoryDB> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            OWNER,
            AccountInfo {
                balance,
                ..Default::default()
            },
        );
        if let Some((slot, value)) = storage {
            db.insert_account_storage(OWNER, slot, value).unwrap();
        }
        if beneficiary_exists {
            db.insert_account_info(
                BENEFICIARY,
                AccountInfo {
                    balance: U256::from(1),
                    ..Default::default()
                },
            );
        }
        let mut ctx = RwasmContext::new(db, spec);
        ctx.cfg = CfgEnv::new_with_spec(spec);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();
        // The syscalls run inside a frame of `OWNER`, whose account the journal has loaded.
        ctx.journal_mut().load_account(OWNER).unwrap();
        ctx
    }

    /// Runs one syscall in a frame executing at `OWNER` and returns the interpreter result, the
    /// gas the syscall charged, and the state gas it recorded.
    fn execute(
        ctx: &mut RwasmContext<InMemoryDB>,
        code_hash: B256,
        input: Vec<u8>,
        gas_limit: u64,
    ) -> (InstructionResult, Gas, u64) {
        let mut frame = RwasmFrame::default();
        frame.interpreter.input.target_address = OWNER;
        frame.interpreter.input.account_owner = Some(OWNER);
        frame.interpreter.gas = Gas::new(gas_limit);
        let mr = ForwardInputMemoryReader(input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash,
            input: 0..mr.0.len(),
            fuel_limit: 0,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(gas_limit),
            preloaded_slot_costs: None,
        };

        let result = execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            ctx,
            interruption_inputs,
            mr,
        )
        .unwrap();

        let state_gas_spent = u64::try_from(frame.interpreter.gas.state_gas_spent())
            .expect("these vectors only charge state gas");
        match frame.interrupted_outcome {
            Some(outcome) => {
                let result = outcome.result.expect("syscall returns an outcome");
                (result.result, result.gas, state_gas_spent)
            }
            None => {
                let result = result.into_interpreter_action();
                (
                    result.instruction_result().unwrap(),
                    Gas::new(0),
                    state_gas_spent,
                )
            }
        }
    }

    fn write_input(slot: U256, value: U256) -> Vec<u8> {
        let mut input = vec![0u8; 64];
        input[0..32].copy_from_slice(&slot.to_le_bytes::<32>());
        input[32..64].copy_from_slice(&value.to_le_bytes::<32>());
        input
    }

    /// What the EVM interpreter charges for a cold SSTORE of `new_value` over `original` at
    /// `spec`, split into `(regular, state)` gas.
    fn canonical_sstore_gas(spec: RwasmSpecId, original: U256, new_value: U256) -> (u64, u64) {
        let cfg = CfgEnv::new_with_spec(spec);
        let gas_params = cfg.gas_params();
        let transition = SStoreResult {
            original_value: original,
            present_value: original,
            new_value,
        };
        let regular =
            gas_params.sstore_static_gas() + gas_params.sstore_dynamic_gas(true, &transition, true);
        let state = if cfg.is_amsterdam_eip8037_enabled() {
            gas_params.sstore_state_gas(&transition)
        } else {
            0
        };
        (regular, state)
    }

    /// Writes `new_value` over `original` in `SLOT` through `code_hash` at `spec`.
    fn storage_write(
        spec: RwasmSpecId,
        code_hash: B256,
        original: U256,
        new_value: U256,
    ) -> (InstructionResult, u64, u64) {
        let mut ctx = new_context(spec, U256::ZERO, Some((SLOT, original)), false);
        let (result, gas, state_gas) =
            execute(&mut ctx, code_hash, write_input(SLOT, new_value), GAS_LIMIT);
        if result == InstructionResult::Stop {
            assert_eq!(
                ctx.journal_mut().sload(OWNER, SLOT).unwrap().data,
                new_value
            );
        }
        (result, gas.total_gas_spent(), state_gas)
    }

    #[test]
    fn storage_write_charges_canonical_state_gas_for_new_slot() {
        let new_value = U256::from(0xbeefu64);
        for spec in SPECS {
            let (regular, state) = canonical_sstore_gas(spec, U256::ZERO, new_value);
            assert_eq!(state > 0, spec == RwasmSpecId::AMSTERDAM);
            for code_hash in [SYSCALL_ID_STORAGE_WRITE, SYSCALL_ID_METADATA_STORAGE_WRITE] {
                let (result, total, state_gas) =
                    storage_write(spec, code_hash, U256::ZERO, new_value);
                assert_eq!(result, InstructionResult::Stop);
                assert_eq!(state_gas, state, "{spec:?} {code_hash:?}");
                assert_eq!(total, regular + state, "{spec:?} {code_hash:?}");
            }
        }
    }

    #[test]
    fn storage_write_charges_no_state_gas_when_slot_already_exists() {
        let original = U256::from(0xbeefu64);
        let new_value = U256::from(0xcafeu64);
        for spec in SPECS {
            let (regular, state) = canonical_sstore_gas(spec, original, new_value);
            assert_eq!(state, 0);
            for code_hash in [SYSCALL_ID_STORAGE_WRITE, SYSCALL_ID_METADATA_STORAGE_WRITE] {
                let (result, total, state_gas) =
                    storage_write(spec, code_hash, original, new_value);
                assert_eq!(result, InstructionResult::Stop);
                assert_eq!(state_gas, 0, "{spec:?} {code_hash:?}");
                assert_eq!(total, regular, "{spec:?} {code_hash:?}");
            }
        }
    }

    #[test]
    fn storage_write_runs_out_of_fuel_on_state_gas_under_amsterdam() {
        let new_value = U256::from(0xbeefu64);
        let (regular, state) = canonical_sstore_gas(RwasmSpecId::AMSTERDAM, U256::ZERO, new_value);
        assert!(state > 0);

        // The regular price alone is one state-gas term short.
        let mut ctx = new_context(RwasmSpecId::AMSTERDAM, U256::ZERO, None, false);
        let (result, _, _) = execute(
            &mut ctx,
            SYSCALL_ID_STORAGE_WRITE,
            write_input(SLOT, new_value),
            regular,
        );
        assert_eq!(result, InstructionResult::OutOfFuel);

        let mut ctx = new_context(RwasmSpecId::AMSTERDAM, U256::ZERO, None, false);
        let (result, gas, _) = execute(
            &mut ctx,
            SYSCALL_ID_STORAGE_WRITE,
            write_input(SLOT, new_value),
            regular + state,
        );
        assert_eq!(result, InstructionResult::Stop);
        assert_eq!(gas.total_gas_spent(), regular + state);
    }

    /// What the EVM interpreter charges for a SELFDESTRUCT to a cold beneficiary at `spec`,
    /// split into `(regular, state)` gas.
    fn canonical_selfdestruct_gas(spec: RwasmSpecId, creates_beneficiary: bool) -> (u64, u64) {
        let cfg = CfgEnv::new_with_spec(spec);
        let gas_params = cfg.gas_params();
        let regular = 5000 + gas_params.selfdestruct_cost(creates_beneficiary, true);
        let state = if cfg.is_amsterdam_eip8037_enabled() && creates_beneficiary {
            gas_params.new_account_state_gas()
        } else {
            0
        };
        (regular, state)
    }

    /// Self-destructs `OWNER` (holding `balance`) to `BENEFICIARY` at `spec`.
    fn destroy(spec: RwasmSpecId, balance: U256, beneficiary_exists: bool) -> (u64, u64) {
        let mut ctx = new_context(spec, balance, None, beneficiary_exists);
        let (result, gas, state_gas) = execute(
            &mut ctx,
            SYSCALL_ID_DESTROY_ACCOUNT,
            BENEFICIARY.to_vec(),
            GAS_LIMIT,
        );
        assert_eq!(result, InstructionResult::Stop);
        (gas.total_gas_spent(), state_gas)
    }

    #[test]
    fn destroy_account_charges_canonical_state_gas_for_created_beneficiary() {
        for spec in SPECS {
            let (regular, state) = canonical_selfdestruct_gas(spec, true);
            assert_eq!(state > 0, spec == RwasmSpecId::AMSTERDAM);
            let (total, state_gas) = destroy(spec, U256::from(1), false);
            assert_eq!(state_gas, state, "{spec:?}");
            assert_eq!(total, regular + state, "{spec:?}");
        }
    }

    #[test]
    fn destroy_account_charges_no_state_gas_without_a_top_up() {
        // An existing beneficiary is not created, and a value-less self-destruct creates nothing.
        for spec in SPECS {
            let (regular, state) = canonical_selfdestruct_gas(spec, false);
            assert_eq!(state, 0);
            for (balance, beneficiary_exists) in [(U256::from(1), true), (U256::ZERO, false)] {
                let (total, state_gas) = destroy(spec, balance, beneficiary_exists);
                assert_eq!(state_gas, 0, "{spec:?}");
                assert_eq!(total, regular, "{spec:?}");
            }
        }
    }
}

#[cfg(test)]
mod static_call_frame_tests {
    use super::*;
    use crate::syscall::CALL_INPUT_HARD_CAP;
    use fluentbase_sdk::{
        syscall::{SYSCALL_ID_CALL, SYSCALL_ID_CALL_CODE},
        FUEL_DENOM_RATE,
    };
    use revm::{
        handler::system_interruption::SystemInterruptionInputs,
        interpreter::{CallScheme, CallValue, FrameInput},
    };

    const CONTRACT: Address = address!("2222222222222222222222222222222222222222");
    const CALLEE: Address = address!("3333333333333333333333333333333333333333");
    const GAS_LIMIT: u64 = 1_000_000;

    /// Raises a CALL-family syscall from a frame executing `CONTRACT` and returns what the host
    /// decided to do next.
    fn execute_call_syscall(code_hash: B256, is_static: bool, value: U256) -> NextAction {
        execute_call_syscall_with_input_len(code_hash, is_static, value, None)
    }

    /// Like [`execute_call_syscall`], with the syscall's input range stretched to `input_len`
    /// bytes while the guest memory behind it stays 52 bytes long.
    fn execute_call_syscall_with_input_len(
        code_hash: B256,
        is_static: bool,
        value: U256,
        input_len: Option<usize>,
    ) -> NextAction {
        let mut ctx: RwasmContext<InMemoryDB> =
            RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();

        let mut frame = RwasmFrame::default();
        frame.interpreter.input.target_address = CONTRACT;
        frame.interpreter.runtime_flag.is_static = is_static;
        frame.interpreter.gas = Gas::new(GAS_LIMIT);

        let mut input = vec![0u8; 52];
        input[0..20].copy_from_slice(CALLEE.as_slice());
        input[20..52].copy_from_slice(&value.to_le_bytes::<32>());
        let mr = ForwardInputMemoryReader(input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id: 0,
            code_hash,
            input: 0..input_len.unwrap_or(mr.0.len()),
            fuel_limit: GAS_LIMIT * FUEL_DENOM_RATE,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas: Gas::new(GAS_LIMIT),
            preloaded_slot_costs: None,
        };
        execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        )
        .unwrap()
    }

    #[test]
    fn call_code_with_value_inside_static_frame_opens_a_frame() {
        // CALLCODE moves the value from the caller to itself, so EIP-214 does not forbid it inside
        // a static context the way it forbids CALL with value.
        let NextAction::NewFrame(FrameInput::Call(inputs)) =
            execute_call_syscall(SYSCALL_ID_CALL_CODE, true, U256::ONE)
        else {
            panic!("CALLCODE with value must open a call frame inside a static context");
        };
        assert_eq!(inputs.scheme, CallScheme::CallCode);
        assert!(
            inputs.is_static,
            "the static flag must propagate into the callee frame"
        );
        assert_eq!(inputs.value, CallValue::Transfer(U256::ONE));
        assert_eq!(inputs.target_address, CONTRACT);
        assert_eq!(inputs.caller, CONTRACT);
        assert_eq!(inputs.bytecode_address, CALLEE);
    }

    /// An input range above the hard cap halts before any of it is read; a range at the cap
    /// passes the length check and reaches the memory read, which the 52-byte guest memory
    /// behind the range cannot satisfy.
    #[test]
    fn call_input_above_hard_cap_halts_before_reading() {
        for code_hash in [SYSCALL_ID_CALL, SYSCALL_ID_CALL_CODE] {
            let NextAction::Return(result) = execute_call_syscall_with_input_len(
                code_hash,
                false,
                U256::ZERO,
                Some(CALL_INPUT_HARD_CAP + 1),
            ) else {
                panic!("an input above the hard cap must halt");
            };
            assert_eq!(result.result, InstructionResult::MalformedBuiltinParams);
        }
        let NextAction::Return(result) = execute_call_syscall_with_input_len(
            SYSCALL_ID_CALL,
            false,
            U256::ZERO,
            Some(CALL_INPUT_HARD_CAP),
        ) else {
            panic!("an input at the hard cap must reach the memory read and fail there");
        };
        assert_eq!(result.result, InstructionResult::MemoryOutOfBounds);
    }

    #[test]
    fn call_with_value_inside_static_frame_halts() {
        let NextAction::Return(result) = execute_call_syscall(SYSCALL_ID_CALL, true, U256::ONE)
        else {
            panic!("CALL with value must halt inside a static context");
        };
        assert_eq!(
            result.result,
            InstructionResult::StateChangeDuringStaticCall
        );
    }
}

/// A terminal syscall halt ends the frame, so the host must finish its bookkeeping for the
/// runtime that raised the syscall instead of only handing back a result.
mod terminal_halt_tests {
    use super::*;
    use fluentbase_runtime::{default_runtime_executor, RuntimeContext, RuntimeExecutor};
    use fluentbase_sdk::{
        import_linker_v1_preview, syscall::SYSCALL_ID_CALL, BytecodeOrHash, FUEL_DENOM_RATE,
    };
    use revm::handler::system_interruption::SystemInterruptionInputs;
    use rwasm::{CompilationConfig, RwasmModule};

    const CONTRACT: Address = address!("2222222222222222222222222222222222222222");
    const CALLEE: Address = address!("3333333333333333333333333333333333333333");
    const GAS_LIMIT: u64 = 1_000_000;

    /// Runs a contract that raises `_exec` and returns the call id the executor saved it under.
    fn suspend_interrupting_contract() -> u32 {
        let wasm = wat::parse_str(
            r#"(module
                (import "fluentbase_v1preview" "_exec"
                    (func $exec (param i32 i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (func (export "main")
                    i32.const 0 i32.const 0 i32.const 0 i32.const 0 i32.const 0
                    call $exec
                    drop))"#,
        )
        .unwrap();
        let config = CompilationConfig::default()
            .with_entrypoint_name("main".into())
            .with_import_linker(import_linker_v1_preview());
        let (module, _) = RwasmModule::compile(config, &wasm).unwrap();
        let result = default_runtime_executor().execute(
            BytecodeOrHash::Bytecode {
                bytecode: module,
                hash: B256::with_last_byte(0x36),
                address: Address::ZERO,
            },
            RuntimeContext::default()
                .with_fuel_limit(100_000)
                .with_call_depth(1),
        );
        assert!(result.exit_code > 0, "contract must interrupt: {result:?}");
        result.exit_code as u32
    }

    /// Only a runtime that is still saved can serve a memory read.
    fn is_suspended(call_id: u32) -> bool {
        default_runtime_executor()
            .memory_read(call_id, 0, &mut [0u8; 4])
            .is_ok()
    }

    /// Raises CALL with value from a static frame executing `CONTRACT`, which halts the frame
    /// before any gas is charged or any child frame is created.
    fn halt_static_call_with_value(call_id: u32, gas: Gas) -> NextAction {
        let mut ctx: RwasmContext<InMemoryDB> =
            RwasmContext::new(InMemoryDB::default(), RwasmSpecId::PRAGUE);
        ctx.cfg = CfgEnv::new_with_spec(RwasmSpecId::PRAGUE);
        ctx.block = BlockEnv::default();
        ctx.tx = TxEnv::default();

        let mut frame = RwasmFrame::default();
        frame.interpreter.input.target_address = CONTRACT;
        frame.interpreter.runtime_flag.is_static = true;
        frame.interpreter.gas = gas;

        let mut input = vec![0u8; 52];
        input[0..20].copy_from_slice(CALLEE.as_slice());
        input[20..52].copy_from_slice(&U256::ONE.to_le_bytes::<32>());
        let mr = ForwardInputMemoryReader(input.into());

        let interruption_inputs = SystemInterruptionInputs {
            call_id,
            code_hash: SYSCALL_ID_CALL,
            input: 0..mr.0.len(),
            fuel_limit: GAS_LIMIT * FUEL_DENOM_RATE,
            state: STATE_MAIN,
            fuel16_ptr: 0,
            gas,
            preloaded_slot_costs: None,
        };
        execute_rwasm_interruption::<_, NoOpInspector>(
            &mut frame,
            None,
            &mut ctx,
            interruption_inputs,
            mr,
        )
        .expect("the syscall must not fail the transaction")
    }

    #[test]
    fn terminal_halt_forgets_the_suspended_runtime() {
        default_runtime_executor().reset_call_id_counter();
        let call_id = suspend_interrupting_contract();
        assert!(is_suspended(call_id));

        let NextAction::Return(result) = halt_static_call_with_value(call_id, Gas::new(GAS_LIMIT))
        else {
            panic!("CALL with value must halt inside a static context");
        };
        assert_eq!(
            result.result,
            InstructionResult::StateChangeDuringStaticCall
        );
        assert!(
            !is_suspended(call_id),
            "a halted frame must not keep its runtime suspended for the rest of the transaction"
        );
    }

    /// On a halt the parent rebuilds its reservoir from the child's reservoir and state gas, so
    /// the halt has to report the frame's live tracker rather than a fresh spent-only one.
    #[test]
    fn terminal_halt_reports_the_frame_gas_tracker() {
        let mut gas = Gas::new_with_regular_gas_and_reservoir(GAS_LIMIT, 5_000);
        assert!(gas.record_state_cost(1_000));
        assert!(
            gas.reservoir() > 0,
            "the reservoir must survive the state charge"
        );

        let NextAction::Return(result) = halt_static_call_with_value(0, gas) else {
            panic!("CALL with value must halt inside a static context");
        };
        assert_eq!(
            result.result,
            InstructionResult::StateChangeDuringStaticCall
        );
        assert_eq!(result.gas.reservoir(), gas.reservoir());
        assert_eq!(result.gas.state_gas_spent(), gas.state_gas_spent());
        assert_eq!(result.gas.state_gas_spent(), 1_000);
    }
}

/// `TX_GAS_LIMIT_CAP` is the chain's per-transaction gas limit cap: the default Fluent
/// configuration carries it, and pre-execution validation enforces it.
mod tx_gas_limit_cap {
    use crate::{RwasmBuilder, RwasmContext, RwasmSpecId};
    use fluentbase_sdk::{Address, TX_GAS_LIMIT_CAP, U256};
    use revm::{
        context::{
            result::{EVMError, ExecutionResult, InvalidTransaction},
            BlockEnv, TxEnv,
        },
        database::InMemoryDB,
        primitives::TxKind,
        state::AccountInfo,
        ExecuteEvm,
    };

    fn transact(gas_limit: u64) -> Result<ExecutionResult<crate::RwasmHaltReason>, String> {
        let caller = Address::repeat_byte(0x11);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::MAX,
                ..Default::default()
            },
        );
        let mut ctx = RwasmContext::new(db, RwasmSpecId::OSAKA);
        ctx.cfg = crate::fluent_cfg(RwasmSpecId::OSAKA);
        ctx.block = BlockEnv {
            gas_limit: u64::MAX,
            basefee: 0,
            ..Default::default()
        };
        let mut evm = ctx.build_rwasm();
        let tx = TxEnv {
            caller,
            kind: TxKind::Call(Address::repeat_byte(0x22)),
            gas_limit,
            gas_price: 0,
            ..Default::default()
        };
        match evm.transact(tx) {
            Ok(res) => Ok(res.result.map_haltreason(crate::RwasmHaltReason::from)),
            Err(EVMError::Transaction(InvalidTransaction::TxGasLimitGreaterThanCap {
                gas_limit,
                cap,
            })) => Err(format!("cap: gas_limit {gas_limit} > cap {cap}")),
            Err(err) => Err(format!("other: {err:?}")),
        }
    }

    #[test]
    fn a_transaction_above_the_cap_is_rejected_before_execution() {
        let err = transact(TX_GAS_LIMIT_CAP + 1).unwrap_err();
        assert_eq!(
            err,
            format!(
                "cap: gas_limit {} > cap {}",
                TX_GAS_LIMIT_CAP + 1,
                TX_GAS_LIMIT_CAP
            )
        );
    }

    #[test]
    fn a_transaction_at_the_cap_executes() {
        let result = transact(TX_GAS_LIMIT_CAP).unwrap();
        assert!(result.is_success(), "{result:?}");
    }
}
