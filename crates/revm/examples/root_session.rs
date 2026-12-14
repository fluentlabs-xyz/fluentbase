//! A root-owned A -> B -> C flow with shared journal storage and child rollback.
//! Run: cargo run -p fluentbase-revm --example root_session
//! The fixed syscall charge here is illustrative; a production STF supplies its own pricing.
use fluentbase_revm::preimages::JournalCodePreimages;
use fluentbase_runtime::session::{ExecRequest, ExecutionStep, HostResponse, RootExecutionSession};
use fluentbase_sdk::{
    import_linker_v1_preview,
    syscall::{SYSCALL_ID_STORAGE_READ, SYSCALL_ID_STORAGE_WRITE},
    ExitCode, STATE_MAIN,
};
use revm::{
    context::JournalTr,
    database::InMemoryDB,
    primitives::{Address, Bytes, B256, U256},
    state::{AccountInfo, Bytecode},
    Journal,
};
use rwasm::{CompilationConfig, RwasmModule};
use std::vec::Vec;

fn code(wat: &str) -> Bytecode {
    let wasm = wat::parse_str(wat).unwrap();
    let (module, _) = RwasmModule::compile(
        CompilationConfig::default()
            .with_entrypoint_name("main".into())
            .with_import_linker(import_linker_v1_preview()),
        &wasm,
    )
    .unwrap();
    Bytecode::new_rwasm(module, None)
}

fn account(db: &mut InMemoryDB, address: Address, code: Bytecode) {
    db.insert_account_info(
        address,
        AccountInfo {
            code_hash: code.hash_slow(),
            code: Some(code),
            nonce: 1,
            ..Default::default()
        },
    );
}

fn escaped(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("\\{b:02x}")).collect()
}

fn app(child: B256, body: &str) -> Bytecode {
    code(&format!(
        r#"(module
        (import "fluentbase_v1preview" "_exec" (func $exec (param i32 i32 i32 i32 i32) (result i32)))
        (import "fluentbase_v1preview" "_read_output" (func $read (param i32 i32 i32)))
        (import "fluentbase_v1preview" "_exit" (func $exit (param i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "{}")
        (data (i32.const 64) "{}")
        (data (i32.const 96) "{}")
        (func (export "main") {body}))"#,
        escaped(child.as_slice()),
        escaped(SYSCALL_ID_STORAGE_WRITE.as_slice()),
        escaped(SYSCALL_ID_STORAGE_READ.as_slice())
    ))
}

fn store(value: u8) -> String {
    format!("i32.const 160 i32.const {value} i32.store8 \
        i32.const 64 i32.const 128 i32.const 64 i32.const 0 i32.const 0 call $exec if unreachable end")
}
fn check(value: u8) -> String {
    format!("i32.const 96 i32.const 128 i32.const 32 i32.const 0 i32.const 0 call $exec if unreachable end \
        i32.const 192 i32.const 0 i32.const 32 call $read \
        i32.const 192 i32.load8_u i32.const {value} i32.ne if unreachable end")
}
fn call_child(expect_success: bool) -> String {
    format!("i32.const 0 i32.const 0 i32.const 0 i32.const 0 i32.const {STATE_MAIN} call $exec {} if unreachable end",
        if expect_success { "" } else { "i32.eqz" })
}

// A root authorizes the target, validates its schema and checks the allowance before state work.
fn service_storage(
    journal: &mut Journal<InMemoryDB>,
    address: Address,
    request: &ExecRequest,
) -> HostResponse {
    const COST: u64 = 100;
    if request.fuel_limit < COST {
        return HostResponse::new(ExitCode::OutOfFuel, vec![], request.fuel_limit, 0);
    }
    let write = request.target == SYSCALL_ID_STORAGE_WRITE && request.input.len() == 64;
    let read = request.target == SYSCALL_ID_STORAGE_READ && request.input.len() == 32;
    if !write && !read {
        return HostResponse::new(ExitCode::MalformedBuiltinParams, vec![], COST, 0);
    }
    let slot = U256::from_le_slice(&request.input[..32]);
    let output = if write {
        journal
            .sstore(address, slot, U256::from_le_slice(&request.input[32..]))
            .unwrap();
        vec![]
    } else {
        journal
            .sload(address, slot)
            .unwrap()
            .data
            .to_le_bytes::<32>()
            .to_vec()
    };
    HostResponse::new(ExitCode::Ok, output, COST, 0)
}

fn run() -> (U256, U256, u64) {
    // A=1; B checks 1, writes 2; C checks 2, writes 3 and reverts;
    // B sees 2 again, writes 4; A sees 4. Every storage request goes to the STF.
    let c = app(
        B256::ZERO,
        &format!("{} {} i32.const -1 call $exit", check(2), store(3)),
    );
    let c_hash = c.hash_slow();
    let b = app(
        c_hash,
        &format!(
            "{} {} {} {} {}",
            check(1),
            store(2),
            call_child(false),
            check(2),
            store(4)
        ),
    );
    let b_hash = b.hash_slow();
    let a = app(
        b_hash,
        &format!("{} {} {}", store(1), call_child(true), check(4)),
    );
    let a_hash = a.hash_slow();
    let address = Address::with_last_byte(0xa1);
    let mut db = InMemoryDB::default();
    account(&mut db, address, a);
    account(&mut db, Address::with_last_byte(0xb1), b);
    account(&mut db, Address::with_last_byte(0xc1), c);
    db.insert_account_storage(address, U256::ZERO, U256::from(7))
        .unwrap();
    let mut journal = Journal::<InMemoryDB>::new(db);
    journal.load_account(address).unwrap();
    let root = journal.checkpoint();
    let _transaction = journal.checkpoint();
    let mut checkpoints = Vec::new();
    let mut returned = Vec::new();
    let mut host_calls = 0;
    let mut step = RootExecutionSession::new()
        .start(
            &mut JournalCodePreimages::new(&mut journal),
            a_hash,
            Bytes::new(),
            1_000_000,
            STATE_MAIN,
        )
        .unwrap();
    let total_fuel = loop {
        step = match step {
            ExecutionStep::Yielded(pending)
                if [b_hash, c_hash].contains(&pending.request().target) =>
            {
                checkpoints.push(journal.checkpoint());
                pending
                    .call(&mut JournalCodePreimages::new(&mut journal))
                    .unwrap()
            }
            ExecutionStep::Yielded(pending) => {
                let response = service_storage(&mut journal, address, pending.request());
                host_calls += 1;
                pending.resume(response).unwrap()
            }
            ExecutionStep::Returned(child) => {
                let checkpoint = checkpoints.pop().unwrap();
                let hash = child.child_code_hash();
                if hash == c_hash {
                    assert_eq!(child.result().exit_code, ExitCode::Panic.into_i32());
                    journal.checkpoint_revert(checkpoint);
                } else {
                    assert_eq!(child.result().exit_code, 0);
                    journal.checkpoint_commit();
                }
                returned.push(hash);
                child.resume_parent().unwrap()
            }
            ExecutionStep::Finished(result) => {
                assert_eq!(result.exit_code, 0);
                assert!(result.fuel_consumed >= host_calls * 100);
                assert_eq!(returned, [c_hash, b_hash]);
                assert!(checkpoints.is_empty());
                assert_eq!(
                    journal.sload(address, U256::ZERO).unwrap().data,
                    U256::from(4)
                );
                journal.checkpoint_commit();
                break result.fuel_consumed;
            }
        };
    };
    // The completed root can also be reverted by its owner without losing the original prestate.
    let final_value = journal.sload(address, U256::ZERO).unwrap().data;
    journal.checkpoint_revert(root);
    let reverted_value = journal.sload(address, U256::ZERO).unwrap().data;
    assert_eq!(reverted_value, U256::from(7));
    (final_value, reverted_value, total_fuel)
}

#[cfg(not(test))]
fn main() {
    let (value, reverted, fuel) = run();
    println!("A -> B -> C: final slot={value}, outer rollback={reverted}, fuel={fuel}");
}

#[test]
fn abc_interruption_flow_shares_a_revm_journal_and_rolls_back_c() {
    let (value, reverted, _) = run();
    assert_eq!(value, U256::from(4));
    assert_eq!(reverted, U256::from(7));
}

#[test]
fn invalid_or_unfunded_requests_do_not_touch_state() {
    let mut journal = Journal::<InMemoryDB>::new(InMemoryDB::default());
    let mut request = ExecRequest {
        caller_code_hash: B256::ZERO,
        target: SYSCALL_ID_STORAGE_WRITE,
        input: Bytes::new(),
        fuel_limit: 100,
        state: 0,
        depth: 1,
    };
    assert_eq!(
        service_storage(&mut journal, Address::ZERO, &request).exit_code,
        ExitCode::MalformedBuiltinParams.into_i32()
    );
    request.input = vec![0; 64].into();
    request.fuel_limit = 0;
    assert_eq!(
        service_storage(&mut journal, Address::ZERO, &request).exit_code,
        ExitCode::OutOfFuel.into_i32()
    );
    assert!(journal.evm_state().is_empty());
}
