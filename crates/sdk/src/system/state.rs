use crate::{Address, Bytes, SharedContextInputV1, U256};
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};
use fluentbase_types::system::{
    JournalStorage, RuntimeInterruptionOutcomeV1, RuntimeNewFrameInputV1,
};
use rwasm_core::N_MAX_RECURSION_DEPTH;
use spin::{Mutex, MutexGuard, Once};

pub struct RecoverableState {
    pub(super) storage: JournalStorage,
    pub(super) contract_metadata: Bytes,
    pub(super) input: Bytes,
    pub(super) context: SharedContextInputV1,
    pub(super) output: Vec<u8>,
    pub(super) interruption_outcome: Option<RuntimeInterruptionOutcomeV1>,
    pub(super) unique_key: u32,
    pub(super) intermediary_input: Option<Bytes>,
    // pub(super) balance: U256,
    pub(super) transfers: Option<Vec<(Address, U256)>>,
}

impl RecoverableState {
    pub(super) fn new(input: RuntimeNewFrameInputV1) -> Self {
        let RuntimeNewFrameInputV1 {
            metadata,
            input,
            context,
            storage,
            // balance,
            ..
        } = input;
        let context = SharedContextInputV1::decode_from_slice(context.as_ref()).unwrap();
        Self {
            storage: JournalStorage::new(storage.unwrap_or_default()),
            contract_metadata: metadata,
            input,
            context,
            output: vec![],
            interruption_outcome: None,
            unique_key: next_unique_key(),
            intermediary_input: None,
            // If balance is not passed then we assume it's ZERO (aka not supported or legacy contract)
            // balance: balance.unwrap_or(U256::ZERO),
            transfers: None,
        }
    }

    pub(super) fn remember(self: HeldState) {
        let mut recoverable_state = lock_state_context();
        recoverable_state.push(self);
    }

    pub(super) fn recover() -> HeldState {
        let mut recoverable_state = lock_state_context();
        let Some(state) = recoverable_state.pop() else {
            unreachable!("missing cached evm state, can't resume execution")
        };
        state
    }
}

pub fn lock_state_context<'a>() -> MutexGuard<'a, Vec<HeldState>> {
    static SAVED_STATE_CONTEXT: Once<Mutex<Vec<HeldState>>> = Once::new();
    let cached_state =
        SAVED_STATE_CONTEXT.call_once(|| Mutex::new(Vec::with_capacity(N_MAX_RECURSION_DEPTH)));
    // The best we can do here is panic and fallback into `FatalExternalError`, because it means that
    //  the runtime state is corrupted, and it's much safer juts to crash. If mutex is locked, then we bypassed
    // the fatal handler somehow, or it's massive memory corruption (maybe because of shared memory or
    // incorrect system memory cleanup).
    if cached_state.is_locked() {
        unreachable!("spin mutex is locked, looks like runtime corruption");
    }
    cached_state.lock()
}

pub(super) fn next_unique_key() -> u32 {
    static NEXT_STATE_KEY: AtomicU32 = AtomicU32::new(0);
    // Safety: 1k TPS gives ~50 days of key rotation that seems safe enough, especially since we reset state every transaction
    NEXT_STATE_KEY.fetch_add(1, Ordering::Relaxed)
}

impl RecoverableState {
    /// As `new`, for a frame whose context is at hand as a structure and that brings no storage.
    pub(super) fn start(metadata: Bytes, input: Bytes, context: SharedContextInputV1) -> Self {
        Self {
            storage: JournalStorage::new(Default::default()),
            contract_metadata: metadata,
            input,
            context,
            output: vec![],
            interruption_outcome: None,
            unique_key: next_unique_key(),
            intermediary_input: None,
            transfers: None,
        }
    }
}

/// The state of a frame, as the frame that runs and those that wait hold it.
///
/// The Wasm moves the whole state when a frame waits and goes on. It is deployed, so it keeps
/// that; every other build moves a pointer.
#[cfg(target_arch = "wasm32")]
pub type HeldState = RecoverableState;
#[cfg(not(target_arch = "wasm32"))]
pub type HeldState = alloc::boxed::Box<RecoverableState>;
