use crate::EvmTestingContextWithGenesis;
use core::str::from_utf8;
use fluentbase_codec::byteorder::LittleEndian;
use fluentbase_contracts::FLUENTBASE_EXAMPLES_GREETING;
use fluentbase_sdk::{
    address, byteorder::ByteOrder, bytes, compile_rwasm_maybe_system, syscall::SYSCALL_ID_CALL,
    Address, FUEL_DENOM_RATE, STATE_MAIN, TX_GAS_LIMIT_CAP, U256,
};
use fluentbase_testing::{EvmTestingContext, TxBuilder};
use hex_literal::hex;
use revm::context::result::{EVMError, ExecutionResult, InvalidTransaction, Output};

/// `TX_GAS_LIMIT_CAP` is Fluent's per-transaction gas limit cap: a transaction declaring more is
/// rejected before execution, one declaring exactly the cap executes.
#[test]
fn test_tx_gas_limit_cap() {
    const CALLER: Address = address!("1111111111111111111111111111111111111111");
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    ctx.add_balance(CALLER, U256::from(u128::MAX));

    let mut over = TxBuilder::call(&mut ctx, Address::ZERO)
        .caller(CALLER)
        .gas_limit(TX_GAS_LIMIT_CAP + 1);
    over.block.gas_limit = u64::MAX;
    let err = over.try_exec().unwrap_err();
    assert!(
        matches!(
            err,
            EVMError::Transaction(InvalidTransaction::TxGasLimitGreaterThanCap { gas_limit, cap })
                if gas_limit == TX_GAS_LIMIT_CAP + 1 && cap == TX_GAS_LIMIT_CAP
        ),
        "{err:?}"
    );

    let mut at = TxBuilder::call(&mut ctx, Address::ZERO)
        .caller(CALLER)
        .gas_limit(TX_GAS_LIMIT_CAP);
    at.block.gas_limit = u64::MAX;
    let result = at.try_exec().unwrap();
    assert!(result.is_success(), "{result:?}");
}

/// A contract that pays for nothing by itself, so that a test charges what it names.
fn unmetered(wat: &str) -> Vec<u8> {
    let wasm = wat::parse_str(wat).unwrap();
    compile_rwasm_maybe_system(&Address::ZERO, &wasm)
        .unwrap()
        .bytes
}

/// A contract that charges `fuel` and writes the byte `answer`.
fn answers(fuel: u64, answer: u8) -> Vec<u8> {
    unmetered(&format!(
        r#"(module
            (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
            (import "fluentbase_v1preview" "_charge_fuel" (func $charge_fuel (param i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "\{answer:02x}")
            (func (export "main")
                (call $charge_fuel (i64.const {fuel}))
                (call $write (i32.const 0) (i32.const 1))))"#
    ))
}

#[test]
fn test_simple_nested_call() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    const ACCOUNT1_ADDRESS: Address = address!("1111111111111111111111111111111111111111");
    const ACCOUNT2_ADDRESS: Address = address!("1111111111111111111111111111111111111112");
    const ACCOUNT3_ADDRESS: Address = address!("1111111111111111111111111111111111111113");
    ctx.add_rwasm_contract(ACCOUNT1_ADDRESS, answers(1 * FUEL_DENOM_RATE, 100));
    ctx.add_rwasm_contract(ACCOUNT2_ADDRESS, answers(2 * FUEL_DENOM_RATE, 20));
    let calls = [
        &SYSCALL_ID_CALL.0[..],      // 0..32
        ACCOUNT1_ADDRESS.as_slice(), // 32..
        &[0; 32],                    // no value
        ACCOUNT2_ADDRESS.as_slice(), // 84..
        &[0; 32],                    // no value
    ]
    .concat();
    assert_eq!(calls.len(), 136);
    let fuel = 10 * FUEL_DENOM_RATE;
    let calls: String = calls.iter().map(|byte| format!("\\{byte:02x}")).collect();
    let caller = unmetered(&format!(
        r#"(module
            (import "fluentbase_v1preview" "_exec"
                (func $exec (param i32 i32 i32 i32 i32) (result i32)))
            (import "fluentbase_v1preview" "_read_output"
                (func $read_output (param i32 i32 i32)))
            (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
            (import "fluentbase_v1preview" "_charge_fuel" (func $charge_fuel (param i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{calls}")
            (func (export "main")
                (call $charge_fuel (i64.const {fuel}))
                (drop (call $exec (i32.const 0) (i32.const 32) (i32.const 52)
                    (i32.const 0) (i32.const {STATE_MAIN})))
                (call $read_output (i32.const 200) (i32.const 0) (i32.const 1))
                (drop (call $exec (i32.const 0) (i32.const 84) (i32.const 52)
                    (i32.const 0) (i32.const {STATE_MAIN})))
                (call $read_output (i32.const 201) (i32.const 0) (i32.const 1))
                (i32.store (i32.const 136) (i32.add
                    (i32.load8_u (i32.const 200))
                    (i32.load8_u (i32.const 201))))
                (call $write (i32.const 136) (i32.const 4))))"#
    ));
    ctx.add_rwasm_contract(ACCOUNT3_ADDRESS, caller);
    let result = TxBuilder::call(&mut ctx, ACCOUNT3_ADDRESS)
        .caller(Address::ZERO)
        .gas_price(0)
        .gas_limit(26219)
        .exec();
    println!("{:?}", result);
    assert!(result.is_success());
    let output = result.output().unwrap_or_default();
    assert!(output.len() >= 4);
    let value = LittleEndian::read_i32(output.as_ref());
    assert_eq!(value, 120);
    assert!(result.is_success());
    // 21k is tx cost
    // + 2600 * 2 nested calls
    // + account1, account2 and account3: 1 + 2 + 10 gas
    assert_eq!(result.tx_gas_used(), 21000 + 2 * 2600 + 1 + 2 + 10);
}

#[test]
#[ignore]
fn test_deploy_gas_spend() {
    // deploy greeting WASM contract
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    const DEPLOYER_ADDRESS: Address = Address::ZERO;

    let result = TxBuilder::create(
        &mut ctx,
        DEPLOYER_ADDRESS,
        FLUENTBASE_EXAMPLES_GREETING.wasm_bytecode.into(),
    )
    .exec();
    if !result.is_success() {
        println!("{:?}", result);
        println!(
            "{}",
            from_utf8(result.output().cloned().unwrap_or_default().as_ref()).unwrap_or("")
        );
    }
    // 62030 - init contract cost
    // 67400 - store space cost in fuel
    // 5126 - opcode cost in fuel
    assert_eq!(result.tx_gas_used(), 62030 + (67400 + 5126) / 1000 + 1);
}

#[test]
#[ignore]
fn test_blended_gas_spend_wasm_from_evm() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    const ACCOUNT1_ADDRESS: Address = address!("1111111111111111111111111111111111111111");
    const DEPLOYER_ADDRESS: Address = Address::ZERO;

    let exits = unmetered(
        r#"(module
            (import "fluentbase_v1preview" "_exit" (func $exit (param i32)))
            (import "fluentbase_v1preview" "_charge_fuel" (func $charge_fuel (param i64)))
            (func (export "main")
                (call $charge_fuel (i64.const 1000)) (call $exit (i32.const -1))))"#,
    );
    ctx.add_rwasm_contract(ACCOUNT1_ADDRESS, exits);

    let result = TxBuilder::create(
        &mut ctx,
        DEPLOYER_ADDRESS,
        hex!("608060405260b780600f5f395ff3fe6080604052348015600e575f5ffd5b50600436106026575f3560e01c806365becaf314602a575b5f5ffd5b60306032565b005b5f73111111111111111111111111111111111111111190505f60405180602001604052805f81525090505f5f9050604051825160208401818184375f5f83855f8a6107d0f1935050505050505056fea26469706673582212207eef72b1ab13ead60c06c9a0f00f0a2c74c2438d873e963f3b2bf9a2e092874564736f6c634300081c0033").into(),
    ).exec();
    if !result.is_success() {
        println!("Result: {:?}", result);
        println!(
            "{}",
            from_utf8(result.output().cloned().unwrap_or_default().as_ref()).unwrap_or("")
        );
    }
    let address = match result {
        ExecutionResult::Success { output, .. } => match output {
            Output::Create(_, address) => address.unwrap(),
            _ => panic!("expected 'create'"),
        },
        _ => panic!("expected 'success'"),
    };
    println!("Contract address: {:?}", address);
    let result = TxBuilder::call(&mut ctx, address)
        .caller(address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"))
        .input(bytes!("65becaf3"))
        .exec();

    assert!(result.is_success());
    println!("Result: {:?}", result);
    // 21064 is tx cost
    // + 2600 call cost
    // + 1 call wasm code
    // + 255 evm opcodes cost
    assert_eq!(result.tx_gas_used(), 21064 + 1 + 2600 + 255);
}

#[test]
fn test_blended_gas_spend_evm_from_wasm() {
    let mut ctx = EvmTestingContext::default().with_full_genesis();

    const DEPLOYER_ADDRESS: Address = Address::ZERO;
    const ACCOUNT3_ADDRESS: Address = address!("1111111111111111111111111111111111111113");

    let result = TxBuilder::create(
        &mut ctx,
        DEPLOYER_ADDRESS,
        hex!("6080604052610594806100115f395ff3fe608060405234801561000f575f5ffd5b506004361061003f575f3560e01c80633b2e97481461004357806345773e4e1461007357806348b8bcc314610091575b5f5ffd5b61005d600480360381019061005891906102e5565b6100af565b60405161006a9190610380565b60405180910390f35b61007b6100dd565b6040516100889190610380565b60405180910390f35b61009961011a565b6040516100a69190610380565b60405180910390f35b60605f8273ffffffffffffffffffffffffffffffffffffffff163190506100d58161012f565b915050919050565b60606040518060400160405280600b81526020017f48656c6c6f20576f726c64000000000000000000000000000000000000000000815250905090565b60605f4790506101298161012f565b91505090565b60605f8203610175576040518060400160405280600181526020017f30000000000000000000000000000000000000000000000000000000000000008152509050610282565b5f8290505f5b5f82146101a457808061018d906103d6565b915050600a8261019d919061044a565b915061017b565b5f8167ffffffffffffffff8111156101bf576101be61047a565b5b6040519080825280601f01601f1916602001820160405280156101f15781602001600182028036833780820191505090505b5090505b5f851461027b578180610207906104a7565b925050600a8561021791906104ce565b603061022391906104fe565b60f81b81838151811061023957610238610531565b5b60200101907effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff191690815f1a905350600a85610274919061044a565b94506101f5565b8093505050505b919050565b5f5ffd5b5f73ffffffffffffffffffffffffffffffffffffffff82169050919050565b5f6102b48261028b565b9050919050565b6102c4816102aa565b81146102ce575f5ffd5b50565b5f813590506102df816102bb565b92915050565b5f602082840312156102fa576102f9610287565b5b5f610307848285016102d1565b91505092915050565b5f81519050919050565b5f82825260208201905092915050565b8281835e5f83830152505050565b5f601f19601f8301169050919050565b5f61035282610310565b61035c818561031a565b935061036c81856020860161032a565b61037581610338565b840191505092915050565b5f6020820190508181035f8301526103988184610348565b905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601160045260245ffd5b5f819050919050565b5f6103e0826103cd565b91507fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff8203610412576104116103a0565b5b600182019050919050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601260045260245ffd5b5f610454826103cd565b915061045f836103cd565b92508261046f5761046e61041d565b5b828204905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52604160045260245ffd5b5f6104b1826103cd565b91505f82036104c3576104c26103a0565b5b600182039050919050565b5f6104d8826103cd565b91506104e3836103cd565b9250826104f3576104f261041d565b5b828206905092915050565b5f610508826103cd565b9150610513836103cd565b925082820190508082111561052b5761052a6103a0565b5b92915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52603260045260245ffdfea26469706673582212205f47a1f79c07854bad446dbc1572d306c5758cabc8296071e80f814e5ca99c8b64736f6c634300081c0033").into(),
    ).exec();
    if !result.is_success() {
        println!("Result: {:?}", result);
        println!(
            "{}",
            from_utf8(result.output().cloned().unwrap_or_default().as_ref()).unwrap_or("")
        );
    }
    let address = match result {
        ExecutionResult::Success { output, .. } => match output {
            Output::Create(_, address) => address.unwrap(),
            _ => panic!("expected 'create'"),
        },
        _ => panic!("expected 'success'"),
    };
    println!("Contract address: {:?}", address);

    let call = [
        &SYSCALL_ID_CALL.0[..], // 0..32
        address.as_slice(),     // 32..
        &[0; 32],               // no value
        &bytes!("45773e4e")[..],
    ]
    .concat();
    let call: String = call.iter().map(|byte| format!("\\{byte:02x}")).collect();
    let caller = unmetered(&format!(
        r#"(module
            (import "fluentbase_v1preview" "_exec"
                (func $exec (param i32 i32 i32 i32 i32) (result i32)))
            (import "fluentbase_v1preview" "_charge_fuel" (func $charge_fuel (param i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{call}")
            (func $call
                (drop (call $exec (i32.const 0) (i32.const 32) (i32.const 56)
                    (i32.const 0) (i32.const {STATE_MAIN}))))
            (func (export "main")
                (call $charge_fuel (i64.const 10)) (call $call) (call $call)))"#
    ));
    ctx.add_rwasm_contract(ACCOUNT3_ADDRESS, caller);
    let result = TxBuilder::call(&mut ctx, ACCOUNT3_ADDRESS)
        .caller(address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"))
        .gas_price(0)
        .exec();

    println!("Result: {:?}", result);
    assert!(result.is_success());

    let call_cast = 1;

    // 21064 is tx cost
    // + 2600 cold call cost
    // + 637 evm opcodes cost
    // + 100 warm call cost
    // + 637 evm opcodes cost
    // + 1 call wasm code
    assert_eq!(
        result.tx_gas_used(),
        21000 + 2600 + 637 + 100 + 637 + call_cast
    );
    // TODO(dmitry123): "wasm code cost should be 2, not 1"
}
