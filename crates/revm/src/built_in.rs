//! What follows a run of a runtime that is compiled into this program, see
//! `fluentbase_runtime::built_in`.
use crate::{
    api::RwasmFrame,
    executor::{
        apply_runtime_execution_outcome, get_ownable_account_mut, interrupt, process_halt,
        runtime_answer,
    },
    gas::{sload_cost, sstore_gas, SstoreGasError},
    syscall::MemoryReaderTr,
    NextAction,
};
use fluentbase_runtime::built_in::{End, Root, Run};
use fluentbase_sdk::{
    system::RuntimeInterruptionOutcomeV1, Bytes, SyscallInvocationParams, FUEL_DENOM_RATE, U256,
};
use revm::{
    context::{
        context_interface::cfg::GasParams, journaled_state::JournalLoadError, Cfg, ContextError,
        ContextTr, JournalTr,
    },
    interpreter::interpreter_types::InputsTr,
    Database, Inspector,
};
use rwasm::TrapCode;
use std::vec;

/// This crate's frame, for a built-in runtime that runs in it.
pub(crate) struct Caller<'a, CTX, INSP> {
    pub(crate) frame: &'a mut RwasmFrame,
    pub(crate) ctx: &'a mut CTX,
    pub(crate) inspector: Option<&'a mut INSP>,
}

impl<CTX: ContextTr, INSP: Inspector<CTX>> Root for Caller<'_, CTX, INSP> {
    fn answer(
        &mut self,
        params: SyscallInvocationParams,
        bytes: Bytes,
        fuel_consumed: u64,
    ) -> RuntimeInterruptionOutcomeV1 {
        // DANGER: first the charge. The gas that the frame has left decides what the request does:
        // the stipend below which SSTORE fails, and whether a cold slot or account is loaded at all.
        // Late or forgotten it would give the gas of another frame, and nothing here would fail.
        charge(self.frame, fuel_consumed);
        let inspector = self.inspector.as_deref_mut();
        // DANGER: an error is no answer of the state: the program was not given what is asked. To halt
        // the frame here would make a result of it, and one that the chain does not have.
        match serve(self.frame, self.ctx, inspector, params, bytes) {
            Ok(NextAction::InterruptionResult) => {}
            Ok(NextAction::NewFrame(_) | NextAction::Return(_)) => {
                panic!("a request that is answered in place opens a frame or ends one")
            }
            Err(error) => panic!("a request in place without an answer: {error:?}"),
        }
        let outcome = self.frame.take_interrupted_outcome();
        let outcome = outcome.expect("`InterruptionResult` says that there is one");
        let result = outcome
            .result
            .expect("a request without a frame has a result");
        runtime_answer(result, outcome.halted_frame)
    }

    fn slot(&mut self, slot: U256, value: Option<U256>, fuel_consumed: u64) -> Option<(U256, u64)> {
        let (frame, ctx) = (&mut *self.frame, &mut *self.ctx);
        let eip8037_enabled = ctx.cfg().is_amsterdam_eip8037_enabled();
        // DANGER: all that can fail stays with the request, which alone says how. With the gas for the
        // dearest case there is enough for each, and the state is asked whatever the slot is.
        let dearest = dearest(ctx.cfg().gas_params(), value.is_some());
        let needs = fuel_consumed
            .div_ceil(FUEL_DENOM_RATE)
            .saturating_add(dearest);
        if self.inspector.is_some()
            || value.is_some() && (frame.interpreter.runtime_flag.is_static || eip8037_enabled)
            || frame.interpreter.gas.remaining() < needs
        {
            return None;
        }
        // First the charge, as in `answer`.
        charge(frame, fuel_consumed);
        let address = frame.interpreter.input.target_address();
        let gas = &mut frame.interpreter.gas;
        let before = gas.remaining();
        let done = if let Some(value) = value {
            let gas_params = ctx.cfg().gas_params().clone();
            let store = |skip_cold| {
                let journal = ctx.journal_mut();
                journal.sstore_skip_cold_load(address, slot, value, skip_cold)
            };
            sstore_gas(gas, &gas_params, eip8037_enabled, store).map(|()| U256::ZERO)
        } else {
            let loaded = ctx.journal_mut().sload_skip_cold_load(address, slot, false);
            loaded.map_err(SstoreGasError::Store).and_then(|loaded| {
                let cost = sload_cost(ctx.cfg().gas_params(), loaded.is_cold);
                let paid = gas.record_regular_cost(cost);
                paid.then_some(loaded.data).ok_or(SstoreGasError::OutOfFuel)
            })
        };
        match done {
            Ok(was) => Some((was, before - gas.remaining())),
            Err(SstoreGasError::Store(JournalLoadError::DBError(error))) => {
                panic!("a slot without an answer: {error:?}")
            }
            Err(_) => panic!("a slot costs more than the dearest one"),
        }
    }

    fn gas_left(&self) -> u64 {
        self.frame.interpreter.gas.remaining()
    }
}

/// The most gas that a storage read takes, or a write (but for state gas): of a cold slot, that was empty.
fn dearest(gas_params: &GasParams, is_write: bool) -> u64 {
    let cold = gas_params.cold_storage_cost();
    if !is_write {
        return cold.max(gas_params.warm_storage_read_cost());
    }
    let set = gas_params.sstore_set_without_load_cost();
    let change = set.max(gas_params.sstore_reset_without_cold_load_cost());
    let cost = gas_params.sstore_static_gas() + cold + change;
    // a write needs more than the stipend, whatever it costs
    cost.max(gas_params.call_stipend() + 1)
}

/// Charge the frame what a built-in runtime has consumed.
fn charge(frame: &mut RwasmFrame, fuel_consumed: u64) {
    let gas_consumed = fuel_consumed.div_ceil(FUEL_DENOM_RATE);
    assert!(
        frame.interpreter.gas.record_regular_cost(gas_consumed),
        "a built-in runtime charged more than its frame has"
    );
}

/// Serve a request of a built-in runtime.
fn serve<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    params: SyscallInvocationParams,
    bytes: Bytes,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    // The runtime holds the waiting frame itself, so no saved runtime has this call id.
    let call_id = 0;
    let (slot_costs, mr) = (Some(vec![]), RequestMemoryReader(bytes));
    interrupt(frame, ctx, inspector, call_id, params, slot_costs, mr)
}

/// Charge a run of a built-in runtime and route its end, as `execute_rwasm_frame` and
/// `process_exec_result` do for a run behind the runtime executor.
///
/// What the executor's runtime could fail with ends the program here (see
/// `fluentbase_runtime::built_in`).
pub(crate) fn process_built_in_run<CTX: ContextTr, INSP: Inspector<CTX>>(
    frame: &mut RwasmFrame,
    ctx: &mut CTX,
    inspector: Option<&mut INSP>,
    run: Run,
) -> Result<NextAction, ContextError<<CTX::Db as Database>::Error>> {
    charge(frame, run.fuel_consumed);

    match run.end {
        End::Request { params, bytes } => serve(frame, ctx, inspector, params, bytes),
        End::Outcome(outcome) => {
            let mut exit_code = outcome.exit_code;
            assert!(
                !exit_code.is_fatal_exit_code(),
                "a built-in runtime broke off"
            );
            let target_address = frame.interpreter.input.target_address();
            let ownable_account = get_ownable_account_mut::<CTX>(frame, ctx)?;
            let mut return_data = Bytes::new();
            apply_runtime_execution_outcome(
                &target_address,
                ctx,
                &mut frame.interpreter.gas,
                &mut return_data,
                &mut exit_code,
                ownable_account,
                Some(&[]),
                outcome,
            )?;
            Ok(process_halt(frame, ctx, inspector, exit_code, return_data))
        }
    }
}

/// Reads the bytes that a request of a built-in runtime carries, and nothing else.
struct RequestMemoryReader(Bytes);

impl MemoryReaderTr for RequestMemoryReader {
    fn memory_read(&self, _call_id: u32, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        // Behind the executor other bytes of the runtime's memory would follow. They are not known
        // here, so no result can be given.
        let bytes = offset
            .checked_add(buffer.len())
            .and_then(|end| self.0.get(offset..end))
            .expect("a request reads only the bytes it carries");
        buffer.copy_from_slice(bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(offset: usize, length: usize) -> vec::Vec<u8> {
        let mut buffer = vec![0; length];
        RequestMemoryReader(Bytes::from_static(&[1, 2, 3, 4]))
            .memory_read(0, offset, &mut buffer)
            .expect("reads that end the program return nothing");
        buffer
    }

    #[test]
    fn a_request_offers_its_bytes_at_their_offsets() {
        assert_eq!(read(0, 4), [1, 2, 3, 4]);
        assert_eq!(read(1, 2), [2, 3]);
        assert!(read(4, 0).is_empty());
    }

    #[test]
    fn a_read_beyond_the_request_ends_the_program() {
        for (offset, length) in [(0, 5), (3, 2), (4, 1), (5, 0), (usize::MAX, 1)] {
            let read = std::panic::catch_unwind(|| read(offset, length));
            assert!(read.is_err(), "{length} bytes at {offset} were read");
        }
    }
}
