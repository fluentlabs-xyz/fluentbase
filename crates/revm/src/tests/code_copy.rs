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
    code_copy(bytecode, code_offset, code_length, initial_gas).unwrap()
}

/// The answer and the gas of the syscall, or what it halts the frame with.
fn code_copy(
    bytecode: Bytes,
    code_offset: u64,
    code_length: u64,
    initial_gas: u64,
) -> Result<(Bytes, u64), InstructionResult> {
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

    if let NextAction::Return(halt) = result.unwrap() {
        return Err(halt.result);
    }

    // === Extract results ===
    let returned_data = frame.interrupted_outcome.as_ref().unwrap();
    let output_data = returned_data.result.as_ref().unwrap().output.clone();

    // Get gas_used from the interruption result directly.
    let gas_used = returned_data.result.as_ref().unwrap().gas.total_gas_spent();

    Ok((output_data, gas_used))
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

#[test]
fn test_code_copy_at_the_edges_of_the_code_and_of_a_32_bit_word() {
    let word = 1 << 32;
    let limit = fluentbase_sdk::EXT_CODE_COPY_MAX_COPY_SIZE as u64;
    let bytecode = Bytes::from((1..=100).collect::<Vec<u8>>());
    let offsets = [
        0,
        1,
        99,
        100,
        101,
        word - 1,
        word,
        word + 1,
        word + 99,
        word + 100,
        u64::MAX - 99,
        u64::MAX,
    ];
    for offset in offsets {
        for length in [0, 1, 99, 100, 101, limit] {
            // What the account's code has at the offset, then zeros.
            let start = offset.min(100) as usize;
            let mut expected = bytecode[start..].to_vec();
            expected.resize(length as usize, 0);
            let (output, gas) = test_code_copy_helper(bytecode.clone(), offset, length, 10_000_000);
            assert!(output == expected, "offset {offset}, length {length}");
            assert_eq!(gas, expected_gas(length as usize, false));
        }
        for length in [limit + 1, word - 1, word, word + 4, u64::MAX] {
            assert_eq!(
                code_copy(bytecode.clone(), offset, length, 10_000_000),
                Err(InstructionResult::MalformedBuiltinParams),
                "offset {offset}, length {length}"
            );
        }
    }
}
