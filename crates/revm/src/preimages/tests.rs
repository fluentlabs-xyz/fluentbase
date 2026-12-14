use super::*;
use fluentbase_runtime::session::{ExecutionStep, RootExecutionSession, SessionError};
use fluentbase_sdk::{import_linker_v1_preview, STATE_MAIN};
use revm::{
    context::JournalTr,
    database::InMemoryDB,
    primitives::Address,
    state::{AccountInfo, Bytecode},
    Journal,
};
use rwasm::{CompilationConfig, RwasmModule};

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

#[test]
fn resolves_database_code_on_a_cold_cache() {
    let module = code("(module (func (export \"main\")))");
    let hash = module.hash_slow();
    let mut db = InMemoryDB::default();
    account(&mut db, Address::with_last_byte(1), module);
    let mut journal = Journal::<InMemoryDB>::new(db);
    let step = RootExecutionSession::new()
        .start(
            &mut JournalCodePreimages::new(&mut journal),
            hash,
            Bytes::new(),
            100_000,
            STATE_MAIN,
        )
        .unwrap();
    let ExecutionStep::Finished(result) = step else {
        panic!("expected completion")
    };
    assert_eq!(result.exit_code, 0);
}

#[test]
fn resolves_uncommitted_deployments_from_the_journal() {
    let address = Address::with_last_byte(2);
    let module = code("(module (memory 1) (func (export \"main\")))");
    let hash = module.hash_slow();
    let mut journal = Journal::<InMemoryDB>::new(InMemoryDB::default());
    journal.load_account(address).unwrap();
    journal.set_code(address, module.clone());
    // There is no copy in the underlying DB: this models CREATE/upgrade earlier in this STF.
    assert!(journal.database.code_by_hash(hash).unwrap().is_empty());
    assert_eq!(
        JournalCodePreimages::new(&mut journal)
            .code_by_hash(hash)
            .unwrap(),
        Some(module.original_bytes())
    );
}

#[test]
fn missing_code_is_not_an_empty_successful_application() {
    let mut journal = Journal::<InMemoryDB>::new(InMemoryDB::default());
    assert!(matches!(
        RootExecutionSession::new().start(
            &mut JournalCodePreimages::new(&mut journal),
            B256::repeat_byte(0x33),
            Bytes::new(),
            100_000,
            STATE_MAIN
        ),
        Err(SessionError::MissingCode(_))
    ));
}

#[test]
fn account_code_mapping_tracks_upgrade_and_rollback() {
    let address = Address::with_last_byte(3);
    let old = code("(module (func (export \"main\")))");
    let new = code("(module (memory 1) (func (export \"main\")))");
    let old_hash = old.hash_slow();
    let new_hash = new.hash_slow();
    let mut db = InMemoryDB::default();
    account(&mut db, address, old);
    let mut journal = Journal::<InMemoryDB>::new(db);
    journal.load_account_with_code(address).unwrap();
    let checkpoint = journal.checkpoint();
    journal.set_code(address, new.clone());
    assert_eq!(
        JournalCodePreimages::new(&mut journal)
            .code_by_hash(new_hash)
            .unwrap(),
        Some(new.original_bytes())
    );
    journal.checkpoint_revert(checkpoint);
    assert_eq!(
        journal
            .load_account_with_code(address)
            .unwrap()
            .info
            .code_hash,
        old_hash
    );
    assert!(JournalCodePreimages::new(&mut journal)
        .code_by_hash(new_hash)
        .unwrap()
        .is_none());
}
