use crate::EvmTestingContextWithGenesis;
use alloy_sol_types::{sol, SolCall, SolEvent};
use bytes::BytesMut;
use fluentbase_codec::SolidityABI;
use fluentbase_genesis::GENESIS_CONTRACTS_BY_ADDRESS;
use fluentbase_sdk::{
    address, bytes, compile_rwasm_maybe_system, crypto::crypto_keccak256,
    system::RuntimeExecutionOutcomeV1, Address, Bytes, B256, DEFAULT_UPDATE_GENESIS_AUTH,
    PRECOMPILE_EVM_RUNTIME, PRECOMPILE_IDENTITY, PRECOMPILE_RIPEMD160, PRECOMPILE_RUNTIME_UPGRADE,
    PRECOMPILE_SECP256K1_RECOVER, PRECOMPILE_WEBAUTHN_VERIFIER, U256, UPDATE_GENESIS_PREFIX,
};
use fluentbase_testing::{EvmTestingContext, TxBuilder, TxResultExt};
use hex_literal::hex;
use revm::context::result::{ExecutionResult, HaltReason};

sol! {
    event RuntimeUpgraded(
        address indexed target_address,
        bytes32 indexed genesis_hash,
        string genesis_version,
        bytes32 code_hash
    );

    function upgradeTo(
        address target_address,
        uint256 genesis_hash,
        string genesis_version,
        bytes wasm_bytecode
    );

    function upgradeEvmTo(
        address target_address,
        uint256 genesis_hash,
        string genesis_version,
        bytes evm_bytecode
    );

    function planUpgrade(
        uint256 genesis_hash,
        string genesis_version,
        address[] target_addresses,
        bytes32[] wasm_code_hashes,
        address updater
    );

    function upgradeToPlanned(address target_address, bytes wasm_bytecode);
}

#[test]
fn test_upgrade_solidity_contract_preserves_storage() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    const DEPLOYER_ADDRESS: Address = address!("0x7777777777777777777777777777777777777777");

    // Runtime stores the first ABI argument in slot zero.
    let (contract_address, _) = ctx.deploy_evm_tx_with_gas(
        DEPLOYER_ADDRESS,
        hex!("6007600c60003960076000f360043560005500").into(),
    );
    let old_code = ctx.get_code(contract_address).unwrap().original_bytes();
    let stored_value = B256::from([0x42; 32]);
    let mut store_input = vec![0u8; 4];
    store_input.extend_from_slice(stored_value.as_slice());
    assert!(ctx
        .call_evm_tx(
            DEPLOYER_ADDRESS,
            contract_address,
            store_input.into(),
            None,
            None,
        )
        .is_success());

    // New deployed runtime returns slot zero.
    let new_runtime = bytes!("60005460005260206000f3");
    let mut upgrade_args = BytesMut::new();
    SolidityABI::<(Address, B256, String, Bytes)>::encode_function_args(
        &(
            contract_address,
            B256::ZERO,
            "v1.0.1".to_string(),
            new_runtime.clone(),
        ),
        &mut upgrade_args,
    )
    .unwrap();
    let selector = crypto_keccak256(b"upgradeEvmTo(address,uint256,string,bytes)");
    let mut upgrade_input = selector[..4].to_vec();
    upgrade_input.extend_from_slice(&upgrade_args);

    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        upgrade_input.into(),
        None,
        None,
    );
    assert!(result.is_success(), "{result:?}");
    let upgraded_code = ctx.get_code(contract_address).unwrap();
    assert_ne!(upgraded_code.original_bytes(), old_code);
    let account = ctx.db.cache.accounts.get(&contract_address).unwrap();
    assert_eq!(
        account.storage.get(&U256::ZERO),
        Some(&U256::from_be_slice(stored_value.as_slice()))
    );

    let result = ctx.call_evm_tx(DEPLOYER_ADDRESS, contract_address, Bytes::new(), None, None);
    assert!(result.is_success(), "{result:?}");
    assert_eq!(result.output().unwrap(), stored_value.as_slice());

    let mut recompile_args = BytesMut::new();
    SolidityABI::<(Address,)>::encode_function_args(&(contract_address,), &mut recompile_args)
        .unwrap();
    let selector = crypto_keccak256(b"recompile(address)");
    let mut recompile_input = selector[..4].to_vec();
    recompile_input.extend_from_slice(&recompile_args);
    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        recompile_input.into(),
        None,
        None,
    );
    assert!(!result.is_success());
}

#[test]
fn test_update_account_code_by_auth() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();

    // ----------------------------------------------------
    // 1. Deploy some random EVM bytecode
    // ----------------------------------------------------

    const DEPLOYER_ADDRESS: Address = address!("0x7777777777777777777777777777777777777777");
    let (contract_address, _) = ctx.deploy_evm_tx_with_gas(DEPLOYER_ADDRESS, hex!("60806040526105ae806100115f395ff3fe608060405234801561000f575f80fd5b506004361061003f575f3560e01c80633b2e97481461004357806345773e4e1461007357806348b8bcc314610091575b5f80fd5b61005d600480360381019061005891906102e5565b6100af565b60405161006a919061039a565b60405180910390f35b61007b6100dd565b604051610088919061039a565b60405180910390f35b61009961011a565b6040516100a6919061039a565b60405180910390f35b60605f8273ffffffffffffffffffffffffffffffffffffffff163190506100d58161012f565b915050919050565b60606040518060400160405280600b81526020017f48656c6c6f20576f726c64000000000000000000000000000000000000000000815250905090565b60605f4790506101298161012f565b91505090565b60605f8203610175576040518060400160405280600181526020017f30000000000000000000000000000000000000000000000000000000000000008152509050610282565b5f8290505f5b5f82146101a457808061018d906103f0565b915050600a8261019d9190610464565b915061017b565b5f8167ffffffffffffffff8111156101bf576101be610494565b5b6040519080825280601f01601f1916602001820160405280156101f15781602001600182028036833780820191505090505b5090505b5f851461027b578180610207906104c1565b925050600a8561021791906104e8565b60306102239190610518565b60f81b8183815181106102395761023861054b565b5b60200101907effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff191690815f1a905350600a856102749190610464565b94506101f5565b8093505050505b919050565b5f80fd5b5f73ffffffffffffffffffffffffffffffffffffffff82169050919050565b5f6102b48261028b565b9050919050565b6102c4816102aa565b81146102ce575f80fd5b50565b5f813590506102df816102bb565b92915050565b5f602082840312156102fa576102f9610287565b5b5f610307848285016102d1565b91505092915050565b5f81519050919050565b5f82825260208201905092915050565b5f5b8381101561034757808201518184015260208101905061032c565b5f8484015250505050565b5f601f19601f8301169050919050565b5f61036c82610310565b610376818561031a565b935061038681856020860161032a565b61038f81610352565b840191505092915050565b5f6020820190508181035f8301526103b28184610362565b905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601160045260245ffd5b5f819050919050565b5f6103fa826103e7565b91507fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff820361042c5761042b6103ba565b5b600182019050919050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601260045260245ffd5b5f61046e826103e7565b9150610479836103e7565b92508261048957610488610437565b5b828204905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52604160045260245ffd5b5f6104cb826103e7565b91505f82036104dd576104dc6103ba565b5b600182039050919050565b5f6104f2826103e7565b91506104fd836103e7565b92508261050d5761050c610437565b5b828206905092915050565b5f610522826103e7565b915061052d836103e7565b9250828201905080821115610545576105446103ba565b5b92915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52603260045260245ffdfea2646970667358221220feebf5ace29c3c3146cb63bf7ca9009c2005f349075639d267cfbd817adde3e564736f6c63430008180033").into());

    let result = ctx.call_evm_tx(
        DEPLOYER_ADDRESS,
        contract_address,
        bytes!("45773e4e"),
        None,
        None,
    );
    assert!(result.is_success());

    let account = GENESIS_CONTRACTS_BY_ADDRESS
        .get(&PRECOMPILE_EVM_RUNTIME)
        .unwrap();
    let code = ctx.get_code(PRECOMPILE_EVM_RUNTIME).unwrap();
    assert_eq!(&code.original_bytes(), account.rwasm_bytecode.as_ref());

    // ----------------------------------------------------
    // 2. Deploy Wasm bytecode using V2
    // ----------------------------------------------------

    let wasm_module: Bytes = wat::parse_str(
        r#"
(module
  (memory (export "memory") 1)
  (func (export "main") (param i32 i32) (result i32)
    unreachable
  )
  (func (export "deploy")
    unreachable
  )
)
    "#,
    )
    .unwrap()
    .into();

    let mut upgrade_input = BytesMut::new();
    SolidityABI::<(Address, B256, String, Bytes)>::encode_function_args(
        &(
            PRECOMPILE_EVM_RUNTIME,
            B256::ZERO,
            "v1.0.1".to_string(),
            wasm_module.clone(),
        ),
        &mut upgrade_input,
    )
    .unwrap();
    let upgrade_input = upgrade_input.freeze();
    let mut bytes_input = vec![];
    bytes_input.extend_from_slice(&UPDATE_GENESIS_PREFIX);
    bytes_input.extend_from_slice(&upgrade_input);

    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        bytes_input.into(),
        None,
        None,
    );
    println!("{:?}", result);
    assert!(result.is_success());

    let new_code = ctx.get_code(PRECOMPILE_EVM_RUNTIME).unwrap();
    let rwasm_bytecode_should_be =
        compile_rwasm_maybe_system(&PRECOMPILE_EVM_RUNTIME, &wasm_module)
            .unwrap()
            .rwasm_module
            .serialize();
    assert_eq!(
        new_code.original_bytes().as_ref(),
        &rwasm_bytecode_should_be
    );

    // The upgraded runtime traps on entry. The trap stays inside the frame: the transaction halts
    // deterministically and burns its gas instead of crashing the node.
    let result = ctx.call_evm_tx(
        DEPLOYER_ADDRESS,
        contract_address,
        bytes!("45773e4e"),
        None,
        None,
    );
    result
        .expect_halt()
        .expect_reason(HaltReason::UnknownError)
        .expect_gas_used(3_000_000);
}

/// A system runtime that traps inside a nested call must halt only that frame. The caller runs in
/// the EVM system runtime and is resumed after the interruption; it observes a failed call and
/// finishes normally.
#[test]
fn test_system_runtime_trap_in_nested_call_halts_only_that_frame() {
    const DEPLOYER_ADDRESS: Address = address!("0x7777777777777777777777777777777777777777");
    let mut ctx = EvmTestingContext::default().with_full_genesis();

    // PUSH0 x4; PUSH20 <target>; GAS; STATICCALL; PUSH0; MSTORE; PUSH1 0x20; PUSH0; RETURN
    // Returns the STATICCALL success flag as a 32-byte word.
    let mut runtime = vec![0x5f, 0x5f, 0x5f, 0x5f, 0x73];
    runtime.extend_from_slice(FLUENT_TARGET.as_slice());
    runtime.extend_from_slice(&[0x5a, 0xfa, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let probe_address = deploy_evm_runtime(&mut ctx, DEPLOYER_ADDRESS, &runtime);

    // A system runtime that returns answers the empty call successfully. The target is a Fluent
    // system address: the Ethereum precompile addresses run natively in the host, so an upgrade
    // there would never be executed.
    upgrade_wasm_runtime_with(&mut ctx, FLUENT_TARGET, returning_wasm_module());
    ctx.call_evm_tx(DEPLOYER_ADDRESS, probe_address, Bytes::new(), None, None)
        .expect_ok()
        .expect_output(B256::with_last_byte(1));

    upgrade_wasm_runtime(&mut ctx, FLUENT_TARGET);

    // Now the runtime traps on entry. The nested frame fails and the caller carries on; without
    // containment the node would panic on the child's fatal result.
    ctx.call_evm_tx(DEPLOYER_ADDRESS, probe_address, Bytes::new(), None, None)
        .expect_ok()
        .expect_output(B256::ZERO);
}

/// An EVM runtime that forwards its calldata to `target` with `opcode` (one of CALL, CALLCODE,
/// DELEGATECALL, STATICCALL) and returns whatever the callee returned.
fn forwarding_probe(target: Address, opcode: u8) -> Vec<u8> {
    // CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY; PUSH0 (retLength) PUSH0 (retOffset) CALLDATASIZE
    // (argsLength) PUSH0 (argsOffset) [PUSH0 (value)] PUSH20 target GAS <opcode> POP;
    // RETURNDATASIZE PUSH0 PUSH0 RETURNDATACOPY; RETURNDATASIZE PUSH0 RETURN
    let mut runtime = vec![0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f];
    if matches!(opcode, 0xf1 | 0xf2) {
        runtime.push(0x5f);
    }
    runtime.push(0x73);
    runtime.extend_from_slice(target.as_slice());
    runtime.extend_from_slice(&[0x5a, opcode, 0x50, 0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xf3]);
    runtime
}

/// The Ethereum precompile addresses are served by the native provider before any account code
/// is loaded. The live networks still hold the historical rWASM guests at those addresses, so this
/// installs a runtime that traps on entry at two of them and checks that every way of calling
/// them still yields the native result instead of the trap: a direct transaction, the four call
/// opcodes from EVM bytecode, and an EIP-7702 delegation that designates the address.
#[test]
fn test_native_precompiles_shadow_runtimes_installed_at_their_addresses() {
    const DEPLOYER_ADDRESS: Address = address!("0x7777777777777777777777777777777777777777");
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    ctx.add_balance(DEPLOYER_ADDRESS, U256::from(10u128.pow(18)));

    upgrade_wasm_runtime(&mut ctx, PRECOMPILE_IDENTITY);
    upgrade_wasm_runtime(&mut ctx, PRECOMPILE_SECP256K1_RECOVER);
    for address in [PRECOMPILE_IDENTITY, PRECOMPILE_SECP256K1_RECOVER] {
        assert!(
            !ctx.get_code(address).unwrap().is_empty(),
            "the trapping runtime must sit at {address} for the check to mean anything"
        );
    }

    let input = Bytes::from_static(b"native precompiles shadow whatever code sits at 0x04");
    let expect_echo = |result: &ExecutionResult<fluentbase_revm::RwasmHaltReason>, what: &str| {
        result.expect_ok();
        assert_eq!(
            result.output().map(|b| b.as_ref()),
            Some(input.as_ref()),
            "{what}: the identity precompile did not answer"
        );
    };

    // A transaction straight to the address.
    let result = ctx.call_evm_tx(
        DEPLOYER_ADDRESS,
        PRECOMPILE_IDENTITY,
        input.clone(),
        None,
        None,
    );
    expect_echo(&result, "direct call");
    let words = (input.len() as u64).div_ceil(32);
    let initial = revm::interpreter::gas::calculate_initial_tx_gas(
        revm::primitives::hardfork::SpecId::PRAGUE,
        &input,
        false,
        0,
        0,
        0,
        None,
    );
    assert_eq!(
        result.tx_gas_used(),
        (initial.initial_total_gas() + 15 + 3 * words).max(initial.floor_gas()),
        "direct call: gas is not the identity schedule"
    );

    // Every call opcode from EVM bytecode; `bytecode_address` is the precompile in each case.
    for (name, opcode) in [
        ("CALL", 0xf1),
        ("CALLCODE", 0xf2),
        ("DELEGATECALL", 0xf4),
        ("STATICCALL", 0xfa),
    ] {
        let probe = deploy_evm_runtime(
            &mut ctx,
            DEPLOYER_ADDRESS,
            &forwarding_probe(PRECOMPILE_IDENTITY, opcode),
        );
        let result = ctx.call_evm_tx(DEPLOYER_ADDRESS, probe, input.clone(), None, None);
        expect_echo(&result, name);
    }

    // A nested call to the ecrecover address recovers the signer of the known vector.
    let probe = deploy_evm_runtime(
        &mut ctx,
        DEPLOYER_ADDRESS,
        &forwarding_probe(PRECOMPILE_SECP256K1_RECOVER, 0xfa),
    );
    let result = ctx.call_evm_tx(
        DEPLOYER_ADDRESS,
        probe,
        hex!("18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c000000000000000000000000000000000000000000000000000000000000001c73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75feeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549").into(),
        None,
        None,
    );
    result.expect_ok();
    assert_eq!(
        result.output().map(|b| b.as_ref()),
        Some(hex!("000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b").as_slice()),
        "STATICCALL to ecrecover: the native precompile did not answer"
    );

    // An EIP-7702 account whose designator is the identity address: the delegated bytecode
    // address is the precompile, so the provider answers here as well.
    let signer = crate::eip7702::new_signer();
    let authority = signer.address();
    let auth = crate::eip7702::signed_auth(
        &signer,
        U256::from(ctx.cfg.chain_id),
        PRECOMPILE_IDENTITY,
        0,
    );
    let result = TxBuilder::call7702(&mut ctx, DEPLOYER_ADDRESS, Address::ZERO, vec![auth], None)
        .gas_limit(200_000)
        .exec();
    result.expect_ok();
    assert_eq!(
        ctx.get_code(authority).unwrap().eip7702_address(),
        Some(PRECOMPILE_IDENTITY)
    );
    let result = ctx.call_evm_tx(DEPLOYER_ADDRESS, authority, input.clone(), None, None);
    expect_echo(&result, "EIP-7702 delegation");
}

#[test]
fn test_cant_upgrade_from_incorrect_address() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();

    // ----------------------------------------------------
    // 1. Deploy some random EVM bytecode
    // ----------------------------------------------------

    const DEPLOYER_ADDRESS: Address = address!("0x7777777777777777777777777777777777777777");
    let (contract_address, _) = ctx.deploy_evm_tx_with_gas(DEPLOYER_ADDRESS, hex!("60806040526105ae806100115f395ff3fe608060405234801561000f575f80fd5b506004361061003f575f3560e01c80633b2e97481461004357806345773e4e1461007357806348b8bcc314610091575b5f80fd5b61005d600480360381019061005891906102e5565b6100af565b60405161006a919061039a565b60405180910390f35b61007b6100dd565b604051610088919061039a565b60405180910390f35b61009961011a565b6040516100a6919061039a565b60405180910390f35b60605f8273ffffffffffffffffffffffffffffffffffffffff163190506100d58161012f565b915050919050565b60606040518060400160405280600b81526020017f48656c6c6f20576f726c64000000000000000000000000000000000000000000815250905090565b60605f4790506101298161012f565b91505090565b60605f8203610175576040518060400160405280600181526020017f30000000000000000000000000000000000000000000000000000000000000008152509050610282565b5f8290505f5b5f82146101a457808061018d906103f0565b915050600a8261019d9190610464565b915061017b565b5f8167ffffffffffffffff8111156101bf576101be610494565b5b6040519080825280601f01601f1916602001820160405280156101f15781602001600182028036833780820191505090505b5090505b5f851461027b578180610207906104c1565b925050600a8561021791906104e8565b60306102239190610518565b60f81b8183815181106102395761023861054b565b5b60200101907effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff191690815f1a905350600a856102749190610464565b94506101f5565b8093505050505b919050565b5f80fd5b5f73ffffffffffffffffffffffffffffffffffffffff82169050919050565b5f6102b48261028b565b9050919050565b6102c4816102aa565b81146102ce575f80fd5b50565b5f813590506102df816102bb565b92915050565b5f602082840312156102fa576102f9610287565b5b5f610307848285016102d1565b91505092915050565b5f81519050919050565b5f82825260208201905092915050565b5f5b8381101561034757808201518184015260208101905061032c565b5f8484015250505050565b5f601f19601f8301169050919050565b5f61036c82610310565b610376818561031a565b935061038681856020860161032a565b61038f81610352565b840191505092915050565b5f6020820190508181035f8301526103b28184610362565b905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601160045260245ffd5b5f819050919050565b5f6103fa826103e7565b91507fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff820361042c5761042b6103ba565b5b600182019050919050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601260045260245ffd5b5f61046e826103e7565b9150610479836103e7565b92508261048957610488610437565b5b828204905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52604160045260245ffd5b5f6104cb826103e7565b91505f82036104dd576104dc6103ba565b5b600182039050919050565b5f6104f2826103e7565b91506104fd836103e7565b92508261050d5761050c610437565b5b828206905092915050565b5f610522826103e7565b915061052d836103e7565b9250828201905080821115610545576105446103ba565b5b92915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52603260045260245ffdfea2646970667358221220feebf5ace29c3c3146cb63bf7ca9009c2005f349075639d267cfbd817adde3e564736f6c63430008180033").into());

    let result = ctx.call_evm_tx(
        DEPLOYER_ADDRESS,
        contract_address,
        bytes!("45773e4e"),
        None,
        None,
    );
    assert!(result.is_success());

    let account = GENESIS_CONTRACTS_BY_ADDRESS
        .get(&PRECOMPILE_EVM_RUNTIME)
        .unwrap();
    let code = ctx.get_code(PRECOMPILE_EVM_RUNTIME).unwrap();
    assert_eq!(&code.original_bytes(), account.rwasm_bytecode.as_ref());

    // ----------------------------------------------------
    // 2. Deploy Wasm bytecode using V2
    // ----------------------------------------------------

    let wasm_module: Bytes = wat::parse_str(
        r#"
(module
  (memory (export "memory") 1)
  (func (export "main") (param i32 i32) (result i32)
    unreachable
  )
  (func (export "deploy")
    unreachable
  )
)
    "#,
    )
    .unwrap()
    .into();

    let mut upgrade_input = BytesMut::new();
    SolidityABI::<(Address, B256, String, Bytes)>::encode_function_args(
        &(
            PRECOMPILE_EVM_RUNTIME,
            B256::ZERO,
            "v1.0.1".to_string(),
            wasm_module.clone(),
        ),
        &mut upgrade_input,
    )
    .unwrap();
    let upgrade_input = upgrade_input.freeze();
    let mut bytes_input = vec![];
    bytes_input.extend_from_slice(&UPDATE_GENESIS_PREFIX);
    bytes_input.extend_from_slice(&upgrade_input);

    let result = ctx.call_evm_tx(
        address!("0x1111111111111111111111111111111111111111"),
        PRECOMPILE_RUNTIME_UPGRADE,
        bytes_input.into(),
        None,
        None,
    );
    println!("{:?}", result);
    assert!(!result.is_success());
    // The call must be rejected by the owner check, not by a malformed selector.
    let output = result.output().cloned().unwrap_or_default();
    assert!(
        String::from_utf8_lossy(&output).contains("incorrect caller"),
        "unexpected revert reason: {output:?}"
    );
}

/// A canonical EVM precompile address. The node serves it natively and EVM-facing code queries for
/// these addresses are masked to empty by design, which is why upgrade events must not source their
/// artifact hash from `EXTCODEHASH`.
const CANONICAL_PRECOMPILE_TARGET: Address = PRECOMPILE_RIPEMD160;
/// A Fluent system address, outside the canonical precompile range and therefore unmasked.
const FLUENT_TARGET: Address = PRECOMPILE_WEBAUTHN_VERIFIER;
const UPDATER_ADDRESS: Address = address!("0x8888888888888888888888888888888888888888");

#[test]
fn test_system_runtime_genesis_hints_pass_upgrade_validation() {
    for (address, contract) in GENESIS_CONTRACTS_BY_ADDRESS.iter() {
        if !fluentbase_sdk::is_execute_using_system_runtime(address) {
            continue;
        }
        let module = rwasm::RwasmModule::new_checked(&contract.rwasm_bytecode)
            .unwrap()
            .0;
        fluentbase_runtime::runtime::validate_system_runtime(&module.hint_section, *address)
            .unwrap_or_else(|error| {
                panic!("{} ({address}) failed validation: {error}", contract.name)
            });
    }
}

#[test]
fn test_system_runtime_upgrade_rejects_incompatible_main_without_state_changes() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let target = PRECOMPILE_WEBAUTHN_VERIFIER;
    let old_code = ctx.get_code(target).unwrap().original_bytes();
    let wasm: Bytes = wat::parse_str(
        r#"(module
        (memory (export "memory") 1)
        (func (export "main") (param i32 i32) (result i64) i64.const 0))"#,
    )
    .unwrap()
    .into();
    // The contract's rWasm compiler accepts this signature, but SystemRuntime reads an i32.
    assert!(compile_rwasm_maybe_system(&target, &wasm).is_ok());
    let input = upgradeToCall {
        target_address: target,
        genesis_hash: U256::ZERO,
        genesis_version: "invalid-runtime".to_string(),
        wasm_bytecode: wasm,
    }
    .abi_encode();
    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        input.into(),
        None,
        None,
    );
    assert!(!result.is_success(), "{result:?}");
    assert!(result.logs().is_empty());
    assert_eq!(ctx.get_code(target).unwrap().original_bytes(), old_code);
}

/// A minimal system runtime that succeeds: `main` writes an empty `RuntimeExecutionOutcomeV1`,
/// as the SDK's `finalize` does, and both entrypoints return the success exit code.
fn returning_wasm_module() -> Bytes {
    let outcome = RuntimeExecutionOutcomeV1::default().encode();
    let data: String = outcome.iter().map(|b| format!("\\{b:02x}")).collect();
    wat::parse_str(format!(
        r#"
(module
  (import "fluentbase_v1preview" "_write" (func $_write (param i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "{data}")
  (func (export "main") (param i32 i32) (result i32)
    i32.const 0
    i32.const {len}
    call $_write
    i32.const 0
  )
  (func (export "deploy") (result i32)
    i32.const 0
  )
)
    "#,
        len = outcome.len()
    ))
    .unwrap()
    .into()
}

/// A minimal WASM runtime, valid enough to compile but small enough to keep upgrade tests cheap.
fn upgrade_wasm_module() -> Bytes {
    wat::parse_str(
        r#"
(module
  (memory (export "memory") 1)
  (func (export "main") (param i32 i32) (result i32)
    unreachable
  )
  (func (export "deploy")
    unreachable
  )
)
    "#,
    )
    .unwrap()
    .into()
}

/// The rWasm bytes an upgrade of `target_address` installs, compiled here rather than read back out
/// of state, so the expected hash is derived independently of the contract under test.
fn installed_rwasm_bytecode(target_address: Address, wasm_module: &Bytes) -> Vec<u8> {
    compile_rwasm_maybe_system(&target_address, wasm_module)
        .unwrap()
        .rwasm_module
        .serialize()
}

/// Decodes the single `RuntimeUpgraded` log of a successful upgrade with a standard Solidity log
/// decoder (`alloy-sol-types`), not with the encoder the contract itself uses.
fn decode_runtime_upgraded(logs: &[revm::primitives::Log]) -> RuntimeUpgraded {
    let log = logs
        .iter()
        .find(|log| log.topics().first() == Some(&RuntimeUpgraded::SIGNATURE_HASH))
        .expect("no RuntimeUpgraded event emitted");
    RuntimeUpgraded::decode_raw_log(log.topics().iter().copied(), &log.data.data)
        .expect("failed to decode RuntimeUpgraded")
}

/// Deploys hand-assembled EVM runtime bytecode by wrapping it in init code that returns it.
fn deploy_evm_runtime(ctx: &mut EvmTestingContext, deployer: Address, runtime: &[u8]) -> Address {
    let runtime_len = runtime.len() as u8;
    // Copy the runtime tail (12 bytes in) out of the init code and return it.
    let mut init_bytecode = vec![
        0x60,
        runtime_len,
        0x60,
        0x0c,
        0x60,
        0x00,
        0x39,
        0x60,
        runtime_len,
        0x60,
        0x00,
        0xf3,
    ];
    init_bytecode.extend_from_slice(runtime);
    let (address, _) = ctx.deploy_evm_tx_with_gas(deployer, init_bytecode.into());
    address
}

/// Reads `EXTCODEHASH` the way an ordinary EVM caller would — through deployed EVM bytecode — so
/// the precompile masking rules apply.
fn evm_ext_code_hash(ctx: &mut EvmTestingContext, address: Address) -> B256 {
    const DEPLOYER_ADDRESS: Address = address!("0x9999999999999999999999999999999999999999");
    // PUSH20 <address>; EXTCODEHASH; PUSH0; MSTORE; PUSH1 0x20; PUSH0; RETURN
    let mut runtime = vec![0x73u8];
    runtime.extend_from_slice(address.as_slice());
    runtime.extend_from_slice(&[0x3f, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let probe_address = deploy_evm_runtime(ctx, DEPLOYER_ADDRESS, &runtime);
    let result = ctx.call_evm_tx(DEPLOYER_ADDRESS, probe_address, Bytes::new(), None, None);
    assert!(result.is_success(), "{result:?}");
    B256::from_slice(result.output().unwrap())
}

/// Upgrades `target_address` with `upgradeTo` and returns the emitted event plus the artifact hash
/// computed independently from the submitted WASM.
fn upgrade_wasm_runtime(
    ctx: &mut EvmTestingContext,
    target_address: Address,
) -> (RuntimeUpgraded, B256) {
    upgrade_wasm_runtime_with(ctx, target_address, upgrade_wasm_module())
}

/// Installs `wasm_module` at `target_address` through the runtime-upgrade contract.
pub(crate) fn upgrade_wasm_runtime_with(
    ctx: &mut EvmTestingContext,
    target_address: Address,
    wasm_module: Bytes,
) -> (RuntimeUpgraded, B256) {
    let input = upgradeToCall {
        target_address,
        genesis_hash: U256::ZERO,
        genesis_version: "v1.0.1".to_string(),
        wasm_bytecode: wasm_module.clone(),
    }
    .abi_encode();

    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        input.into(),
        None,
        None,
    );
    assert!(result.is_success(), "{result:?}");

    let installed = installed_rwasm_bytecode(target_address, &wasm_module);
    assert_eq!(
        ctx.get_code(target_address)
            .unwrap()
            .original_bytes()
            .as_ref(),
        &installed,
        "installed bytecode differs from the compiled artifact"
    );

    (
        decode_runtime_upgraded(result.logs()),
        crypto_keccak256(&installed),
    )
}

#[test]
fn test_wasm_upgrade_emits_installed_code_hash_for_canonical_precompile() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let (event, expected_code_hash) = upgrade_wasm_runtime(&mut ctx, CANONICAL_PRECOMPILE_TARGET);

    assert_eq!(event.target_address, CANONICAL_PRECOMPILE_TARGET);
    assert_ne!(
        event.code_hash,
        B256::ZERO,
        "canonical precompile upgrade emitted a zero artifact hash"
    );
    assert_eq!(event.code_hash, expected_code_hash);

    // The masking that broke the event must stay in place for ordinary EVM callers.
    assert_eq!(
        evm_ext_code_hash(&mut ctx, CANONICAL_PRECOMPILE_TARGET),
        B256::ZERO,
        "EXTCODEHASH stopped masking a canonical precompile"
    );
}

#[test]
fn test_wasm_upgrade_emits_installed_code_hash_for_fluent_target() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let (event, expected_code_hash) = upgrade_wasm_runtime(&mut ctx, FLUENT_TARGET);

    assert_eq!(event.target_address, FLUENT_TARGET);
    assert_ne!(event.code_hash, B256::ZERO);
    assert_eq!(event.code_hash, expected_code_hash);
    // Unmasked targets keep reporting the same hash through the public EVM query.
    assert_eq!(
        evm_ext_code_hash(&mut ctx, FLUENT_TARGET),
        expected_code_hash
    );
}

#[test]
fn test_planned_upgrade_emits_installed_code_hash_for_canonical_precompile() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let target_address = CANONICAL_PRECOMPILE_TARGET;
    let wasm_module = upgrade_wasm_module();

    let plan_input = planUpgradeCall {
        genesis_hash: U256::ZERO,
        genesis_version: "v1.0.1".to_string(),
        target_addresses: vec![target_address],
        wasm_code_hashes: vec![crypto_keccak256(wasm_module.as_ref())],
        updater: UPDATER_ADDRESS,
    }
    .abi_encode();
    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        plan_input.into(),
        None,
        None,
    );
    assert!(result.is_success(), "{result:?}");

    let upgrade_input = upgradeToPlannedCall {
        target_address,
        wasm_bytecode: wasm_module.clone(),
    }
    .abi_encode();
    let result = ctx.call_evm_tx(
        UPDATER_ADDRESS,
        PRECOMPILE_RUNTIME_UPGRADE,
        upgrade_input.into(),
        None,
        None,
    );
    assert!(result.is_success(), "{result:?}");

    let expected_code_hash =
        crypto_keccak256(&installed_rwasm_bytecode(target_address, &wasm_module));
    let event = decode_runtime_upgraded(result.logs());
    assert_eq!(event.target_address, target_address);
    assert_ne!(
        event.code_hash,
        B256::ZERO,
        "planned upgrade emitted a zero artifact hash"
    );
    assert_eq!(event.code_hash, expected_code_hash);
}

#[test]
fn test_evm_upgrade_emits_installed_code_hash_for_canonical_precompile() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let target_address = CANONICAL_PRECOMPILE_TARGET;
    let evm_runtime = bytes!("60005460005260206000f3");

    let input = upgradeEvmToCall {
        target_address,
        genesis_hash: U256::ZERO,
        genesis_version: "v1.0.1".to_string(),
        evm_bytecode: evm_runtime.clone(),
    }
    .abi_encode();
    let result = ctx.call_evm_tx(
        DEFAULT_UPDATE_GENESIS_AUTH,
        PRECOMPILE_RUNTIME_UPGRADE,
        input.into(),
        None,
        None,
    );
    assert!(result.is_success(), "{result:?}");

    let event = decode_runtime_upgraded(result.logs());
    assert_eq!(event.target_address, target_address);
    assert_ne!(
        event.code_hash,
        B256::ZERO,
        "canonical precompile EVM upgrade emitted a zero artifact hash"
    );
    assert_eq!(event.code_hash, crypto_keccak256(evm_runtime.as_ref()));

    assert_eq!(
        evm_ext_code_hash(&mut ctx, target_address),
        B256::ZERO,
        "EXTCODEHASH stopped masking a canonical precompile"
    );
}
