//! Three separately built compilers write the rWasm of the chain: the genesis build, the Wasm runtime and
//! the runtime-upgrade contract. All of them have to be the one that this workspace has.
use crate::{update_account::upgrade_wasm_runtime_with, EvmTestingContextWithGenesis};
use fluentbase_contracts::{FLUENTBASE_EXAMPLES_GREETING, FLUENTBASE_EXAMPLES_KECCAK};
use fluentbase_genesis::GENESIS_CONTRACTS_BY_ADDRESS;
use fluentbase_sdk::{
    admit_rwasm_maybe_system, compile_rwasm_maybe_system, compile_wasm_to_rwasm, Address, Bytes,
};
use fluentbase_testing::EvmTestingContext;
use rwasm::v2::Module;
use std::{collections::BTreeSet, fs, path::Path};

/// The bytes of releases of the compiler differ here: the tail call takes another room on the stack.
const TAIL_CALL: &str = r#"(module
    (type $sum (func (param i32 i32 i32) (result i32)))
    (memory (export "memory") 1) (table 1 funcref) (elem (i32.const 0) $sum)
    (func $sum (type $sum) (i32.add (local.get 0) (i32.add (local.get 1) (local.get 2))))
    (func $tail (param i32 i32) (result i32)
      (return_call_indirect (type $sum)
        (local.get 0) (local.get 1) (i32.const 7) (i32.const 0)))
    (func (export "deploy"))
    (func (export "main") (drop (call $tail (i32.const 1) (i32.const 2)))))"#;

#[test]
fn every_workspace_takes_one_revision_of_rwasm() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let locks = [".", "contracts", "examples", "e2e/evm", "e2e/codec"];
    let sources: BTreeSet<String> = locks
        .iter()
        .flat_map(|workspace| {
            let lock = fs::read_to_string(root.join(workspace).join("Cargo.lock")).unwrap();
            let packages = lock.split("[[package]]").map(str::to_owned);
            let rwasm: Vec<_> = packages
                .filter(|package| package.contains("\nname = \"rwasm\"\n"))
                .collect();
            assert_eq!(rwasm.len(), 1, "{workspace}");
            rwasm.into_iter().map(|package| {
                let mut lines = package.lines();
                lines
                    .find(|line| line.starts_with("source"))
                    .unwrap()
                    .into()
            })
        })
        .collect();
    assert_eq!(sources.len(), 1, "{sources:?}");
}

#[test]
fn the_three_compilers_of_the_chain_write_what_this_one_does() {
    let mut of_the_genesis = 0;
    for (address, contract) in GENESIS_CONTRACTS_BY_ADDRESS.iter() {
        let raw = &contract.rwasm_bytecode;
        if !raw.starts_with(&[0xef, 0x52]) {
            continue;
        }
        let name = contract.name;
        let module = Module::decode(raw).expect(name);
        assert_eq!(admit_rwasm_maybe_system(address, &module), Ok(()), "{name}");
        let source = module.source().expect(name);
        let again = compile_rwasm_maybe_system(address, source).expect(name);
        assert!(again.bytes == **raw, "{name}");
        of_the_genesis += 1;
    }
    assert!(of_the_genesis > 5);

    let mut ctx = EvmTestingContext::default().with_full_genesis();
    let contracts: [Bytes; 3] = [
        wat::parse_str(TAIL_CALL).unwrap().into(),
        FLUENTBASE_EXAMPLES_GREETING.wasm_bytecode.into(),
        FLUENTBASE_EXAMPLES_KECCAK.wasm_bytecode.into(),
    ];
    for (number, wasm) in (1u8..).zip(contracts) {
        let target = Address::repeat_byte(number);
        // it compares the bytes itself
        upgrade_wasm_runtime_with(&mut ctx, target, wasm.clone());
        let upgraded = ctx.get_code(target).unwrap().original_bytes();
        let upgraded = Module::decode(&upgraded).unwrap();
        assert_eq!(upgraded.source(), Some(&wasm[..]), "contract {number}");

        let address = ctx.deploy_evm_tx(Address::ZERO, wasm.clone());
        let deployed = ctx.get_code(address).unwrap().original_bytes();
        let expected = compile_wasm_to_rwasm(&wasm).unwrap();
        assert!(deployed == expected.bytes, "contract {number}");
        // a contract that a user deploys carries its Wasm too
        assert_eq!(expected.module.source(), Some(&wasm[..]));
    }
}
