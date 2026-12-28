//! What a contract learns of the contracts that it calls: how they end, what they cost and what
//! they give back, under the limit that it sets.
use crate::EvmTestingContextWithGenesis;
use fluentbase_sdk::{
    address,
    syscall::{SYSCALL_ID_CALL, SYSCALL_ID_STORAGE_WRITE},
    Address, ExitCode, STATE_MAIN, U256,
};
use fluentbase_testing::{EvmTestingContext, TxBuilder};
use rwasm::TrapCode;

const CALLER: Address = address!("1111111111111111111111111111111111111111");
const CALLED: Address = address!("2222222222222222222222222222222222222222");
/// 10,000 gas, in fuel.
const LIMIT: u64 = 200_000;

fn escaped(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("\\{byte:02x}")).collect()
}

/// Calls [`CALLED`] twice under [`LIMIT`] and writes for each call its exit code, what it consumed
/// and what it refunded.
fn caller() -> Vec<u8> {
    let input = [&SYSCALL_ID_CALL.0[..], CALLED.as_slice(), &[0; 32]].concat();
    let input = escaped(&input);
    wat::parse_str(format!(
        r#"(module
            (import "fluentbase_v1preview" "_exec"
                (func $exec (param i32 i32 i32 i32 i32) (result i32)))
            (import "fluentbase_v1preview" "_write" (func $write (param i32 i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{input}")
            (func $call
                (i64.store (i32.const 200) (i64.const {LIMIT}))
                (i64.store (i32.const 208) (i64.const 0))
                (i32.store (i32.const 196) (call $exec (i32.const 0) (i32.const 32)
                    (i32.const 52) (i32.const 200) (i32.const {STATE_MAIN})))
                (call $write (i32.const 196) (i32.const 20)))
            (func (export "main") (call $call) (call $call)))"#
    ))
    .unwrap()
}

/// Runs `main` with `body` as the called contract, and gives the exit code, the fuel and the
/// refund of each call, and the gas of the transaction.
fn call(body: &str) -> ([(i32, u64, i64); 2], u64) {
    let clear = escaped(&SYSCALL_ID_STORAGE_WRITE.0);
    let called = wat::parse_str(format!(
        r#"(module
            (import "fluentbase_v1preview" "_exec"
                (func $exec (param i32 i32 i32 i32 i32) (result i32)))
            (import "fluentbase_v1preview" "_exit" (func $exit (param i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{clear}")
            (func $recurse (call $recurse) (call $recurse))
            (func (export "main") {body}))"#
    ))
    .unwrap();
    let mut ctx = EvmTestingContext::default().with_full_genesis();
    ctx.add_wasm_contract(CALLER, &caller());
    ctx.add_wasm_contract(CALLED, &called);
    ctx.db
        .insert_account_storage(CALLED, U256::ZERO, U256::ONE)
        .unwrap();
    let result = TxBuilder::call(&mut ctx, CALLER).gas_price(0).exec();
    assert!(result.is_success(), "{body}: {result:?}");
    let output = result.output().unwrap();
    assert_eq!(output.len(), 40, "{body}");
    let one = |at: usize| {
        let word = |from: usize| output[at + from..at + from + 8].try_into().unwrap();
        (
            i32::from_le_bytes(output[at..at + 4].try_into().unwrap()),
            u64::from_le_bytes(word(4)),
            i64::from_le_bytes(word(12)),
        )
    };
    ([one(0), one(20)], result.tx_gas_used())
}

#[test]
fn a_caller_sees_the_end_the_fuel_and_the_refund_of_what_it_calls() {
    let left = |code: i32| ([(code, 53_040, 0), (code, 3_040, 0)], 23_965);
    // whoever traps loses all that it was given; the first call pays for the cold account too
    let trapped = |code: TrapCode| {
        let code = ExitCode::from(code).into_i32();
        ([(code, 252_000, 0), (code, 202_000, 0)], 43_861)
    };
    let clear_the_slot = "(drop (call $exec (i32.const 0) (i32.const 32) (i32.const 64)
        (i32.const 0) (i32.const 0)))";
    for (body, expected) in [
        ("", left(0)),
        ("(call $exit (i32.const -1))", left(-1)),
        (
            clear_the_slot,
            ([(0, 153_180, -96_000), (0, 5_180, 0)], 24_279),
        ),
        ("unreachable", trapped(TrapCode::UnreachableCodeReached)),
        (
            "(drop (i32.div_u (i32.const 1) (i32.const 0)))",
            trapped(TrapCode::IntegerDivisionByZero),
        ),
        (
            "(drop (i32.load (i32.const 65536)))",
            trapped(TrapCode::MemoryOutOfBounds),
        ),
        ("(call $recurse)", trapped(TrapCode::StackOverflow)),
        ("(loop $forever br $forever)", trapped(TrapCode::OutOfFuel)),
    ] {
        assert_eq!(call(body), expected, "{body}");
    }
}
