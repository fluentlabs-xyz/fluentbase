use super::*;
use std::convert::Infallible;

fn code(wat: &str) -> (B256, Bytes) {
    let raw: Bytes = crate::runtime::test_contract_module(wat).encode().into();
    (keccak256(&raw), raw)
}

#[test]
fn empty_application_finishes() {
    let (hash, raw) = code("(module (func (export \"main\")))");
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let step = RootExecutionSession::new()
        .start(&mut resolve, hash, Bytes::new(), 10_000, STATE_MAIN)
        .unwrap();
    let ExecutionStep::Finished(result) = step else {
        panic!("expected completion")
    };
    assert_eq!(result.exit_code, 0);
}

fn escaped(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("\\{b:02x}")).collect()
}

fn application(target: B256, body: &str) -> (B256, Bytes) {
    code(&application_wat(target, body))
}

fn application_wat(target: B256, body: &str) -> String {
    format!(
        r#"(module
        (import "fluentbase_v1preview" "_exec" (func $exec (param i32 i32 i32 i32 i32) (result i32)))
        (import "fluentbase_v1preview" "_resume" (func $resume (param i32 i32 i32 i32 i32) (result i32)))
        (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
        (import "fluentbase_v1preview" "_read_output" (func $read (param i32 i32 i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "{}")
        (func (export "main") {body}))"#,
        escaped(target.as_slice())
    )
}

fn invoke() -> String {
    format!("i32.const 0 i32.const 32 i32.const 0 i32.const 0 i32.const {STATE_MAIN} call $exec")
}

fn yielded(step: ExecutionStep) -> SuspendedExecution {
    let ExecutionStep::Yielded(value) = step else {
        panic!("expected a yield: {step:?}")
    };
    value
}

fn finished(step: ExecutionStep) -> InvocationResult {
    let ExecutionStep::Finished(value) = step else {
        panic!("expected completion: {step:?}")
    };
    value
}

#[test]
fn host_result_preserves_memory_and_charges_external_fuel_once() {
    let target = B256::repeat_byte(0x71);
    let (hash, raw) = application(
        target,
        &format!(
            r#"
        i32.const 100 i32.const 65 i32.store8
        {} if unreachable end
        i32.const 100 i32.load8_u i32.const 65 i32.ne if unreachable end
        i32.const 64 i32.const 0 i32.const 1 call $read
        i32.const 64 i32.const 1 call $write
    "#,
            invoke()
        ),
    );
    let run = |fuel, refunded| {
        let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
        let pending = yielded(
            RootExecutionSession::new()
                .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
                .unwrap(),
        );
        assert_eq!(pending.request().target, target);
        assert_eq!(pending.request().depth, 1);
        assert_eq!(pending.request().caller_code_hash, hash);
        assert!(pending.request().input.is_empty());
        finished(
            pending
                .resume(HostResponse::new(ExitCode::Ok, vec![42], fuel, refunded))
                .unwrap(),
        )
    };
    let baseline = run(0, 0);
    let charged = run(1234, -7);
    assert_eq!(baseline.exit_code, 0);
    assert_eq!(charged.output, [42]);
    assert_eq!(charged.fuel_consumed - baseline.fuel_consumed, 1234);
    assert_eq!(charged.fuel_refunded, -7);
}

#[test]
fn hostile_reply_budget_and_continuation_id_are_rejected() {
    let (hash, raw) = application(B256::repeat_byte(0x72), &format!("{} drop", invoke()));
    for positive_status in [false, true] {
        let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
        let pending = yielded(
            RootExecutionSession::new()
                .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
                .unwrap(),
        );
        let reply = if positive_status {
            HostResponse {
                exit_code: 1,
                ..Default::default()
            }
        } else {
            HostResponse {
                fuel_consumed: pending.request().fuel_limit + 1,
                ..Default::default()
            }
        };
        assert_eq!(
            pending.resume(reply).unwrap_err(),
            ExitCode::MalformedBuiltinParams
        );
    }
}

#[test]
fn input_bounds_are_checked_before_allocating_the_requested_buffer() {
    let wat = application_wat(B256::repeat_byte(0x73), &format!(
        "i32.const 0 i32.const 65530 i32.const 2147483647 i32.const 0 i32.const {STATE_MAIN} call $exec drop"
    ));
    // a deployed contract pays for the length that it names, and could not pay for this one
    let wasm = wat::parse_str(wat).unwrap();
    let raw: Bytes = fluentbase_types::compile_rwasm_maybe_system(&Address::ZERO, &wasm)
        .unwrap()
        .bytes
        .into();
    let hash = keccak256(&raw);
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    assert!(matches!(
        RootExecutionSession::new().start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN),
        Err(SessionError::Execution(ExitCode::MemoryOutOfBounds))
    ));
}

#[test]
fn guests_cannot_use_root_resume_even_for_the_first_application() {
    let (hash, raw) = application(
        B256::ZERO,
        "i32.const 1 i32.const -1 i32.const -1 i32.const 0 i32.const -1 call $resume drop",
    );
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let result = finished(
        RootExecutionSession::new()
            .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap(),
    );
    assert_eq!(result.exit_code, ExitCode::RootCallOnly.into_i32());
}

#[test]
fn nested_abc_returns_to_the_root_before_each_parent_resume() {
    let host = B256::repeat_byte(0x74);
    let (c, c_raw) = application(host, &format!("{} if unreachable end", invoke()));
    let (b, b_raw) = application(
        c,
        &format!(
            "i32.const 100 i32.const 66 i32.store8 {} if unreachable end \
         i32.const 100 i32.load8_u i32.const 66 i32.ne if unreachable end",
            invoke()
        ),
    );
    let (a, a_raw) = application(
        b,
        &format!(
            "i32.const 100 i32.const 65 i32.store8 {} if unreachable end \
         i32.const 100 i32.const 1 call $write",
            invoke()
        ),
    );
    let run = |extra_fuel| {
        let mut resolve = |hash| {
            Ok::<_, Infallible>(if hash == a {
                Some(a_raw.clone())
            } else if hash == b {
                Some(b_raw.clone())
            } else if hash == c {
                Some(c_raw.clone())
            } else {
                None
            })
        };
        let mut step = RootExecutionSession::new()
            .start(&mut resolve, a, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap();
        let mut returned = Vec::new();
        loop {
            step = match step {
                ExecutionStep::Yielded(pending) if pending.request().target == host => {
                    assert_eq!(pending.request().depth, 3);
                    pending
                        .resume(HostResponse::new(ExitCode::Ok, vec![], extra_fuel, 17))
                        .unwrap()
                }
                ExecutionStep::Yielded(pending) => pending.call(&mut resolve).unwrap(),
                ExecutionStep::Returned(child) => {
                    returned.push(child.child_code_hash());
                    child.resume_parent().unwrap()
                }
                ExecutionStep::Finished(result) => {
                    assert_eq!(returned, [c, b]);
                    assert_eq!(result.exit_code, 0);
                    assert_eq!(result.output, [65]);
                    assert_eq!(result.fuel_refunded, 17);
                    break result;
                }
            };
        }
    };
    let baseline = run(0);
    let charged = run(999);
    assert_eq!(charged.fuel_consumed - baseline.fuel_consumed, 999);
}

#[test]
fn module_resolution_is_once_while_resident_and_reloads_after_eviction() {
    let (b, b_raw) = code("(module (func (export \"main\")))");
    let (a, a_raw) = application(b, &format!("{} drop {} drop", invoke(), invoke()));
    for evict in [false, true] {
        let mut resolutions = 0;
        let mut resolve = |hash| {
            resolutions += 1;
            Ok::<_, Infallible>(if hash == a {
                Some(a_raw.clone())
            } else if hash == b {
                Some(b_raw.clone())
            } else {
                None
            })
        };
        let mut step = RootExecutionSession::new()
            .start(&mut resolve, a, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap();
        loop {
            step = match step {
                ExecutionStep::Yielded(mut pending) => {
                    if evict {
                        pending.running.session.executor.module_factory =
                            ModuleFactory::new_isolated();
                    }
                    pending.call(&mut resolve).unwrap()
                }
                ExecutionStep::Returned(child) => child.resume_parent().unwrap(),
                ExecutionStep::Finished(result) => {
                    assert_eq!(result.exit_code, 0);
                    break;
                }
            }
        }
        assert_eq!(resolutions, if evict { 3 } else { 2 });
    }
}

#[test]
fn missing_mismatched_and_malformed_preimages_fail_closed() {
    let mut missing = |_: B256| Ok::<_, Infallible>(None);
    assert!(matches!(
        RootExecutionSession::new().start(&mut missing, B256::ZERO, Bytes::new(), 1000, STATE_MAIN),
        Err(SessionError::MissingCode(_))
    ));
    let mut wrong = |_: B256| Ok::<_, Infallible>(Some(Bytes::from_static(b"wrong")));
    assert!(matches!(
        RootExecutionSession::new().start(&mut wrong, B256::ZERO, Bytes::new(), 1000, STATE_MAIN),
        Err(SessionError::CodeHashMismatch { .. })
    ));
    let mut malformed = |_: B256| Ok::<_, Infallible>(Some(Bytes::from_static(b"bad")));
    assert!(matches!(
        RootExecutionSession::new().start(
            &mut malformed,
            keccak256(b"bad"),
            Bytes::new(),
            1000,
            STATE_MAIN
        ),
        Err(SessionError::MalformedCode)
    ));
}

#[test]
fn new_session_does_not_consume_or_reset_legacy_continuations() {
    let (hash, raw) = application(B256::repeat_byte(0x75), &format!("{} drop", invoke()));
    let module = Arc::new(Module::decode(&raw).unwrap());
    let mut legacy = crate::default_runtime_executor();
    legacy.reset_call_id_counter();
    let old = legacy.execute(
        BytecodeOrHash::Bytecode {
            bytecode: module,
            hash,
            address: Address::ZERO,
        },
        RuntimeContext::default()
            .with_fuel_limit(100_000)
            .with_call_depth(1),
    );
    assert!(old.exit_code > 0);
    let params = SyscallInvocationParams::decode(&old.output).unwrap();
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let new = RootExecutionSession::new()
        .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
        .unwrap();
    drop(new);
    let resumed = legacy.resume(old.exit_code as u32, vec![], params.fuel16_ptr, 0, 0, 0);
    assert_eq!(resumed.exit_code, 0);
}

#[test]
fn legacy_and_session_paths_have_identical_output_and_fuel() {
    let (hash, raw) = application(B256::repeat_byte(0x76), &format!(
        "{} drop i32.const 64 i32.const 0 i32.const 1 call $read i32.const 64 i32.const 1 call $write", invoke()));
    let mut legacy = crate::default_runtime_executor();
    legacy.reset_call_id_counter();
    let module = Arc::new(Module::decode(&raw).unwrap());
    let before = legacy.execute(
        BytecodeOrHash::Bytecode {
            bytecode: module,
            hash,
            address: Address::ZERO,
        },
        RuntimeContext::default()
            .with_fuel_limit(100_000)
            .with_call_depth(1),
    );
    assert!(before.exit_code > 0);
    let params = SyscallInvocationParams::decode(&before.output).unwrap();
    let after = legacy.resume(
        before.exit_code as u32,
        vec![77],
        params.fuel16_ptr,
        123,
        0,
        0,
    );
    assert_eq!(after.exit_code, 0);
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let pending = yielded(
        RootExecutionSession::new()
            .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap(),
    );
    let result = finished(
        pending
            .resume(HostResponse::new(ExitCode::Ok, vec![77], 123, 0))
            .unwrap(),
    );
    assert_eq!(result.output, after.output);
    assert_eq!(result.exit_code, after.exit_code);
    assert_eq!(
        result.fuel_consumed,
        before.fuel_consumed + 123 + after.fuel_consumed
    );
}

#[test]
fn fuel_and_refund_tuple_uses_the_existing_guest_abi() {
    let (hash, raw) = application(
        B256::repeat_byte(0x77),
        &format!(
            r#"
        i32.const 128 i64.const 5000 i64.store
        i32.const 0 i32.const 32 i32.const 0 i32.const 128 i32.const {STATE_MAIN} call $exec
        if unreachable end
        i32.const 128 i64.load i64.const 73 i64.ne if unreachable end
        i32.const 136 i64.load i64.const -9 i64.ne if unreachable end
    "#
        ),
    );
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let pending = yielded(
        RootExecutionSession::new()
            .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap(),
    );
    assert_eq!(pending.request().fuel_limit, 5000);
    let result = finished(
        pending
            .resume(HostResponse::new(ExitCode::Ok, vec![], 73, -9))
            .unwrap(),
    );
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.fuel_refunded, -9);
}

#[test]
fn independent_sessions_cannot_reset_each_others_stores() {
    let (hash, raw) = application(B256::repeat_byte(0x78), &format!(
        "{} drop i32.const 64 i32.const 0 i32.const 1 call $read i32.const 64 i32.const 1 call $write", invoke()));
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let first = yielded(
        RootExecutionSession::new()
            .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap(),
    );
    let second = yielded(
        RootExecutionSession::new()
            .start(&mut resolve, hash, Bytes::new(), 100_000, STATE_MAIN)
            .unwrap(),
    );
    // Even identical internal IDs cannot be applied to another session: the owner is consumed.
    assert_eq!(first.call_id, second.call_id);
    assert_eq!(
        finished(
            second
                .resume(HostResponse::new(ExitCode::Ok, vec![22], 0, 0))
                .unwrap()
        )
        .output,
        [22]
    );
    assert_eq!(
        finished(
            first
                .resume(HostResponse::new(ExitCode::Ok, vec![11], 0, 0))
                .unwrap()
        )
        .output,
        [11]
    );
}

#[test]
fn recursive_calls_stop_at_the_existing_depth_limit() {
    let wasm = format!(
        r#"(module
        (import "fluentbase_v1preview" "_exec" (func $exec (param i32 i32 i32 i32 i32) (result i32)))
        (import "fluentbase_v1preview" "_read" (func $read (param i32 i32 i32)))
        (memory 1)
        (func (export "main")
            i32.const 0 i32.const 0 i32.const 32 call $read
            i32.const 0 i32.const 0 i32.const 32 i32.const 0 i32.const {STATE_MAIN} call $exec drop))"#
    );
    let (hash, raw) = code(&wasm);
    let mut resolve = |_: B256| Ok::<_, Infallible>(Some(raw.clone()));
    let mut step = RootExecutionSession::new()
        .start(
            &mut resolve,
            hash,
            hash.as_slice().to_vec().into(),
            10_000_000,
            STATE_MAIN,
        )
        .unwrap();
    let mut max_depth = 0;
    let mut overflow = 0;
    loop {
        step = match step {
            ExecutionStep::Yielded(pending) => {
                max_depth = max_depth.max(pending.request().depth);
                pending.call(&mut resolve).unwrap()
            }
            ExecutionStep::Returned(child) => {
                if child.result().exit_code == ExitCode::CallDepthOverflow.into_i32() {
                    overflow += 1;
                }
                child.resume_parent().unwrap()
            }
            ExecutionStep::Finished(result) => {
                // This application intentionally ignores the failed child, like a low-level CALL.
                assert_eq!(result.exit_code, 0);
                break;
            }
        };
    }
    assert_eq!(max_depth, CALL_STACK_LIMIT);
    assert_eq!(overflow, 1);
}
