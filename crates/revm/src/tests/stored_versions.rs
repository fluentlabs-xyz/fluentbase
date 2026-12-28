//! Which rWasm the chain stores, by both ways to store it, and what a refusal leaves.
use super::runtime_upgrade_validation_tests::upgrade;
use crate::{RwasmBuilder, RwasmContext, RwasmHaltReason, RwasmSpecId};
use fluentbase_evm::types::instruction_result_from_exit_code;
use fluentbase_sdk::{
    compile_rwasm_maybe_system, compile_wasm_to_rwasm, keccak256,
    system::RuntimeExecutionOutcomeV1, Address, Bytes, ExitCode, PRECOMPILE_WASM_RUNTIME, U256,
};
use revm::{
    bytecode::Bytecode,
    context::{result::ExecutionResult, BlockEnv, TxEnv},
    database::InMemoryDB,
    interpreter::InstructionResult,
    primitives::TxKind,
    state::AccountInfo,
    ExecuteEvm,
};
use std::{
    format,
    panic::{catch_unwind, AssertUnwindSafe},
    string::String,
    vec,
    vec::Vec,
};

const KNOWN: u8 = 2;
/// Those of the stack form, which the chain stored once.
const REFUSED: [u8; 2] = [1, 3];
/// `4` is the one that a later compiler takes.
const UNKNOWN: [u8; 3] = [0, 4, u8::MAX];

const CONTRACT: &str = r#"(module (memory (export "memory") 1)
    (func (export "deploy")) (func (export "main")))"#;

const TARGET: Address = Address::repeat_byte(0xee);

/// The module of a deployment, marked as one of this version.
fn deployed(version: u8) -> Vec<u8> {
    let wasm = wat::parse_str(CONTRACT).unwrap();
    let mut raw = compile_wasm_to_rwasm(&wasm).unwrap().bytes;
    raw[2] = version;
    raw
}

/// The module of an upgrade of [`TARGET`], marked as one of this version.
fn installed(version: u8) -> Vec<u8> {
    let wasm = wat::parse_str(CONTRACT).unwrap();
    let mut raw = compile_rwasm_maybe_system(&TARGET, &wasm).unwrap().bytes;
    raw[2] = version;
    raw
}

/// Stands in the place of the chain's compiler and makes `module` of any Wasm.
fn compiler_that_makes(module: &[u8]) -> Bytes {
    let outcome = RuntimeExecutionOutcomeV1 {
        output: module.to_vec().into(),
        ..Default::default()
    };
    let data = outcome.encode();
    let text: String = data.iter().map(|byte| format!("\\{byte:02x}")).collect();
    let wasm = wat::parse_str(format!(
        r#"(module (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
            (memory (export "memory") 1) (data (i32.const 0) "{text}")
            (func (export "main") (param i32 i32) (result i32) (i32.const 0))
            (func (export "deploy") (result i32)
              (call $write (i32.const 0) (i32.const {})) (i32.const 0)))"#,
        data.len()
    ));
    let compiled = compile_rwasm_maybe_system(&PRECOMPILE_WASM_RUNTIME, &wasm.unwrap());
    compiled.unwrap().bytes.into()
}

/// Deploys a contract whose module is `module`, and gives the code and the hash that its account has.
fn deploy(module: &[u8]) -> Result<(Bytes, [u8; 32]), RwasmHaltReason> {
    let caller = Address::repeat_byte(0x11);
    let mut db = InMemoryDB::default();
    let balance = AccountInfo::from_balance(U256::from(1) << 128);
    db.insert_account_info(caller, balance);
    let compiler = Bytecode::new_raw(compiler_that_makes(module));
    let compiler = AccountInfo::default().with_code(compiler);
    db.insert_account_info(PRECOMPILE_WASM_RUNTIME, compiler);
    let mut ctx = RwasmContext::new(db, RwasmSpecId::OSAKA);
    ctx.cfg = crate::fluent_cfg(RwasmSpecId::OSAKA);
    ctx.block = BlockEnv {
        gas_limit: u64::MAX,
        basefee: 0,
        ..Default::default()
    };
    let tx = TxEnv {
        caller,
        kind: TxKind::Create,
        data: wat::parse_str(CONTRACT).unwrap().into(),
        gas_limit: 1_000_000,
        gas_price: 0,
        ..Default::default()
    };
    let done = ctx.build_rwasm().transact(tx).unwrap();
    match done.result.map_haltreason(RwasmHaltReason::from) {
        ExecutionResult::Success { output, .. } => {
            let info = &done.state[output.address().unwrap()].info;
            let code = info.code.as_ref().unwrap().original_bytes();
            Ok((code, info.code_hash.0))
        }
        ExecutionResult::Halt { reason, .. } => Err(reason),
        ExecutionResult::Revert { output, .. } => panic!("reverted: {output:?}"),
    }
}

/// `None` where the run ends for the version, as it does in a program that proves a block.
fn ends_for_the_version<T>(version: u8, run: impl FnOnce() -> T) -> Option<T> {
    let result = catch_unwind(AssertUnwindSafe(run));
    result
        .map_err(|why| {
            let why = why.downcast_ref::<String>().cloned();
            let expected = format!(
                "a contract stores rWasm of version {version}, which this program does not know"
            );
            assert_eq!(why, Some(expected));
        })
        .ok()
}

/// What an upgrade of [`TARGET`] to `raw` ends with, and the code and the hash that it leaves there.
fn upgraded(raw: &[u8]) -> (InstructionResult, Option<(Bytes, [u8; 32])>) {
    let mut ctx = RwasmContext::new(InMemoryDB::default(), RwasmSpecId::OSAKA);
    let result = upgrade(&mut ctx, TARGET, raw);
    let account = ctx.journaled_state.inner.state.get(&TARGET);
    let code = account.map(|account| {
        let code = account.info.code.as_ref().unwrap().original_bytes();
        (code, account.info.code_hash.0)
    });
    (result, code)
}

/// What an upgrade that the host refuses gives: it leaves nothing.
fn refused_upgrade() -> (InstructionResult, Option<(Bytes, [u8; 32])>) {
    let error = ExitCode::MalformedBuiltinParams;
    (instruction_result_from_exit_code(error, true), None)
}

const REFUSED_DEPLOYMENT: Result<(Bytes, [u8; 32]), RwasmHaltReason> =
    Err(RwasmHaltReason::MalformedBuiltinParams);

#[test]
fn a_module_is_stored_as_it_was_written() {
    let as_written = |raw: Vec<u8>| {
        let hash = keccak256(&raw).0;
        (Bytes::from(raw), hash)
    };
    let raw = deployed(KNOWN);
    assert_eq!(deploy(&raw), Ok(as_written(raw)));

    let raw = installed(KNOWN);
    let expected = (InstructionResult::Stop, Some(as_written(raw.clone())));
    assert_eq!(upgraded(&raw), expected);
}

/// What stands behind a module that is deployed goes to its constructor; behind one that is
/// installed nobody would ever read it.
#[test]
fn bytes_behind_a_module_are_no_part_of_the_code() {
    let raw = deployed(KNOWN);
    let (code, _) = deploy(&[&raw[..], b"params"].concat()).unwrap();
    assert_eq!(code[..], raw[..]);

    let raw = installed(KNOWN);
    for behind in [&b"\0"[..], &raw] {
        assert_eq!(upgraded(&[&raw, behind].concat()), refused_upgrade());
    }
}

/// An error of the frame is what a node of this release gives. A newer one may accept the module, so a
/// program must not come to a result at all.
#[test]
fn an_unknown_version_is_an_error_to_a_node_and_the_end_of_a_program() {
    let is_node = cfg!(not(feature = "proving"));
    for version in UNKNOWN {
        let result = ends_for_the_version(version, || deploy(&deployed(version)));
        assert_eq!(result, is_node.then_some(REFUSED_DEPLOYMENT), "{version}");

        let result = ends_for_the_version(version, || upgraded(&installed(version)));
        assert_eq!(result, is_node.then(refused_upgrade), "{version}");
    }
}

/// These bytes are refused by every release alike, so the error is the chain's own result, which a
/// program proves too.
#[test]
fn a_broken_module_and_one_of_the_stack_form_are_errors_of_the_frame() {
    let (deployed_module, installed_module) = (deployed(KNOWN), installed(KNOWN));
    let half = |raw: &[u8]| raw[..raw.len() / 2].to_vec();
    let mut offered = vec![(half(&deployed_module), half(&installed_module))];
    offered.extend(REFUSED.map(|version| (deployed(version), installed(version))));
    for (to_deploy, to_install) in offered {
        let version = to_deploy[2];
        assert_eq!(deploy(&to_deploy), REFUSED_DEPLOYMENT, "{version}");
        assert_eq!(upgraded(&to_install), refused_upgrade(), "{version}");
    }
}
