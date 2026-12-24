//! Code that is decoded when it is run, in a whole transaction.
use crate::{RwasmBuilder, RwasmContext, RwasmHaltReason, RwasmSpecId};
use fluentbase_sdk::{compile_wasm_to_rwasm, Address, Bytes, B256, U256};
use revm::{
    bytecode::Bytecode,
    context::{result::ExecutionResult, BlockEnv, TxEnv},
    database::InMemoryDB,
    primitives::TxKind,
    state::AccountInfo,
    ExecuteEvm,
};
use std::{format, string::String};

const CONTRACT: Address = Address::repeat_byte(0x22);

/// A contract that calls `body`, with the host's `_write`, `_exec` and one page of memory.
fn contract(body: &str) -> Bytes {
    let wasm = wat::parse_str(format!(
        r#"(module
            (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
            (import "fluentbase_v1preview" "_exit" (func $exit (param i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "answer")
            (func (export "main") {body}))"#
    ))
    .unwrap();
    compile_wasm_to_rwasm(&wasm).unwrap().bytes.into()
}

fn call(to: Address, code: Bytecode) -> ExecutionResult<RwasmHaltReason> {
    let caller = Address::repeat_byte(0x11);
    let mut db = InMemoryDB::default();
    let account = |code: Option<Bytecode>| AccountInfo {
        balance: U256::from(1) << 128,
        code_hash: code.as_ref().map_or(B256::ZERO, Bytecode::hash_slow),
        code,
        ..Default::default()
    };
    db.insert_account_info(caller, account(None));
    db.insert_account_info(CONTRACT, account(Some(code)));
    let mut ctx = RwasmContext::new(db, RwasmSpecId::OSAKA);
    ctx.cfg = crate::fluent_cfg(RwasmSpecId::OSAKA);
    ctx.block = BlockEnv {
        gas_limit: u64::MAX,
        basefee: 0,
        ..Default::default()
    };
    let tx = TxEnv {
        caller,
        kind: TxKind::Call(to),
        value: U256::ONE,
        gas_limit: 1_000_000,
        gas_price: 0,
        ..Default::default()
    };
    let result = ctx.build_rwasm().transact(tx).unwrap().result;
    result.map_haltreason(RwasmHaltReason::from)
}

#[test]
fn code_runs_the_same_whether_it_was_decoded_before_or_not() {
    let bodies = [
        "i32.const 0 i32.const 6 call $write",
        "i32.const -1 call $exit",
        "unreachable",
        "(loop $forever br $forever)",
    ];
    let mut outcomes = [0; 3];
    for body in bodies {
        let raw = contract(body);
        let decoded = call(CONTRACT, Bytecode::new_raw(raw.clone()));
        let undecoded = call(CONTRACT, Bytecode::new_rwasm_undecoded(raw));
        assert_eq!(undecoded, decoded, "{body}");
        outcomes[match decoded {
            ExecutionResult::Success { output, .. } => {
                assert_eq!(output.data()[..], b"answer"[..]);
                0
            }
            ExecutionResult::Revert { .. } => 1,
            ExecutionResult::Halt { .. } => 2,
        }] += 1;
    }
    assert!(outcomes.iter().all(|count| *count > 0), "{outcomes:?}");
}

/// Codes that no node can have stored, and why they do not decode.
fn broken() -> [(Bytecode, &'static str); 4] {
    let raw = contract("i32.const 0 i32.const 6 call $write");
    let of_version = |version| {
        let mut raw = raw.to_vec();
        raw[2] = version;
        raw.into()
    };
    let malformed = "malformed rwasm binary";
    [
        (raw.slice(..raw.len() - 1), malformed),
        ([&raw[..], &[0]].concat().into(), malformed),
        (
            of_version(1),
            "a module of the stack form, version 1; deploy it again",
        ),
        (
            of_version(3),
            "a module of the stack form, version 3; deploy it again",
        ),
    ]
    .map(|(raw, why)| (Bytecode::new_rwasm_undecoded(raw), why))
}

#[test]
fn code_that_does_not_decode_ends_the_run_and_gives_no_result() {
    for (code, why) in broken() {
        let hash = code.hash_slow();
        let run = std::panic::catch_unwind(|| call(CONTRACT, code));
        let message = run.expect_err("a result that no node gives");
        assert_eq!(
            message.downcast_ref::<String>().map(String::as_str),
            Some(&*format!("code {hash}: {why}"))
        );
    }
}

#[test]
fn code_that_does_not_decode_and_is_not_run_stops_nothing() {
    for (code, _) in broken() {
        let result = call(Address::repeat_byte(0x33), code);
        assert!(result.is_success(), "{result:?}");
    }
}
