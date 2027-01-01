mod state;

use crate::{
    debug_log, system::state::HeldState, Address, Bytes, ContextReader, SharedAPI, StorageAPI,
    SystemAPI, B256, U256,
};
use alloc::{borrow::Cow, vec, vec::Vec};
pub use fluentbase_types::system::*;
use fluentbase_types::{
    bincode::decode_from_bytes, CryptoAPI, ExitCode, NativeAPI, SyscallInvocationParams,
    SyscallResult,
};
pub use state::lock_state_context;

pub struct SystemContextImpl<API> {
    native_sdk: API,
    state: HeldState,
    interruption: Option<Request>,
    metadata: Option<Bytes>,
}

impl<API: NativeAPI + CryptoAPI> SystemContextImpl<API> {
    #[inline(never)]
    pub fn new(native_sdk: API) -> Self {
        let output_size = native_sdk.output_size() as usize;
        if output_size > 0 {
            let mut state = state::RecoverableState::recover();
            // If we have previously allocated intermediary state then drop it and gc, otherwise
            // this memory blocks gc, and we never deallocate it, which leads to memory leaks.
            // It happens because our `BlockListAllocator` uses a bump-only technique and deallocates
            // head only.
            if let Some(intermediary_input) = state.intermediary_input.take() {
                drop(intermediary_input);
                #[cfg(target_arch = "wasm32")]
                crate::allocator::BlockListAllocator::gc();
            }
            // Output size greater than 0 indicates an interruption outcome
            let mut return_data = vec![0u8; output_size];
            native_sdk.read_output(&mut return_data, 0);
            let (outcome, _) = bincode::decode_from_slice::<RuntimeInterruptionOutcomeV1, _>(
                return_data.as_ref(),
                bincode::config::legacy(),
            )
            .unwrap();
            _ = state.interruption_outcome.insert(outcome);
            return Self {
                native_sdk,
                state,
                interruption: None,
                metadata: None,
            };
        }

        let input_size = native_sdk.input_size() as usize;
        if input_size > 0 {
            // Input size greater than 0 indicates a new frame
            let mut input = vec![0u8; input_size];
            native_sdk.read(&mut input, 0);
            let (input, _): (RuntimeNewFrameInputV1, usize) =
                decode_from_bytes(input.into(), bincode::config::legacy()).unwrap();
            let state = HeldState::from(state::RecoverableState::new(input));
            return Self {
                native_sdk,
                state,
                interruption: None,
                metadata: None,
            };
        }

        // This should never happen
        native_sdk.exit(ExitCode::UnreachableCodeReached);
    }

    #[cfg(target_arch = "wasm32")]
    pub fn panic_handler(_info: &core::panic::PanicInfo) -> ! {
        use crate::{ExitCode, NativeAPI, RwasmContext};
        crate::debug_log!("panic: {}", _info.message());
        let native_sdk = RwasmContext {};
        // We can't forward any errors here into output because we already have corrupted
        // memory state (because of unwinding), so the best we can do is just to exit
        native_sdk.exit(ExitCode::Panic)
    }

    pub fn finalize(self, result: Result<(), ExitCode>) -> ExitCode {
        let exit_code = result.err().unwrap_or(ExitCode::Ok);
        let SystemContextImpl {
            native_sdk,
            state,
            interruption,
            metadata,
        } = self;
        if exit_code == ExitCode::InterruptionCalled {
            let interruption = interruption.unwrap();
            state.remember();
            native_sdk.write(&encoded(&interruption));
            exit_code
        } else {
            let (storage, logs, touched_storage_slots) = state.storage.into_diff();
            let output = RuntimeExecutionOutcomeV1 {
                exit_code,
                output: state.output.into(),
                storage: Some(storage),
                logs,
                new_metadata: metadata,
                touched_storage_slots: Some(touched_storage_slots),
                transfers: state.transfers,
            }
            .encode();
            native_sdk.write(&output);
            exit_code
        }
    }
}

impl<API: Host> SharedAPI for SystemContextImpl<API> {
    fn context(&self) -> impl ContextReader {
        &self.state.context
    }

    fn read(&self, target: &mut [u8], offset: u32) {
        // Safety: This code can panic, and it's intended behavior because it should never happen,
        //  inside the system runtime
        target.copy_from_slice(&self.state.input[offset as usize..offset as usize + target.len()]);
    }

    fn input_size(&self) -> u32 {
        self.state.input.len() as u32
    }

    fn bytes_input(&self) -> Bytes {
        self.state.input.clone()
    }

    fn read_context(&self, _target: &mut [u8], _offset: u32) {
        unimplemented!("read_context")
    }

    fn charge_fuel(&self, fuel_consumed: u64) {
        self.native_sdk.charge_fuel(fuel_consumed);
    }

    fn fuel(&self) -> u64 {
        self.native_sdk.fuel()
    }

    fn write<T: AsRef<[u8]>>(&mut self, output: T) {
        self.state.output.extend_from_slice(output.as_ref());
    }

    fn native_exit(&self, _exit_code: ExitCode) -> ! {
        unimplemented!("native_exit")
    }

    fn native_exec(
        &self,
        _code_hash: B256,
        _input: Cow<'_, [u8]>,
        _fuel_limit: Option<u64>,
        _state: u32,
    ) -> (u64, i64, i32) {
        unimplemented!("native_exec")
    }

    fn return_data(&self) -> Bytes {
        unimplemented!("return_data")
    }

    fn write_transient_storage(&mut self, _slot: U256, _value: U256) -> SyscallResult<()> {
        unimplemented!()
    }

    fn transient_storage(&self, _slot: &U256) -> SyscallResult<U256> {
        unimplemented!("transient_storage")
    }

    fn emit_log<D: AsRef<[u8]>>(&mut self, topics: &[B256], data: D) -> SyscallResult<()> {
        self.state
            .storage
            .emit_log(topics.to_vec(), Bytes::copy_from_slice(data.as_ref()));
        SyscallResult::default()
    }

    fn self_balance(&self) -> SyscallResult<U256> {
        unimplemented!("self_balance")
    }

    fn balance(&self, _address: &Address) -> SyscallResult<U256> {
        unimplemented!("balance")
    }

    fn block_hash(&self, _block_number: u64) -> SyscallResult<B256> {
        unimplemented!("block_hash")
    }

    fn code_size(&self, _address: &Address) -> SyscallResult<u32> {
        unimplemented!("code_size")
    }

    fn code_hash(&self, _address: &Address) -> SyscallResult<B256> {
        unimplemented!("code_hash")
    }

    fn code_copy(
        &self,
        _address: &Address,
        _code_offset: u64,
        _code_length: u64,
    ) -> SyscallResult<Bytes> {
        unimplemented!("code_copy")
    }

    fn create(
        &mut self,
        _salt: Option<U256>,
        _value: &U256,
        _init_code: &[u8],
    ) -> SyscallResult<Bytes> {
        unimplemented!("create")
    }

    fn call(
        &mut self,
        _address: Address,
        _value: U256,
        _input: &[u8],
        _fuel_limit: Option<u64>,
    ) -> SyscallResult<Bytes> {
        unimplemented!("call")
    }

    fn call_code(
        &mut self,
        _address: Address,
        _value: U256,
        _input: &[u8],
        _fuel_limit: Option<u64>,
    ) -> SyscallResult<Bytes> {
        unimplemented!("call_code")
    }

    fn delegate_call(
        &mut self,
        _address: Address,
        _input: &[u8],
        _fuel_limit: Option<u64>,
    ) -> SyscallResult<Bytes> {
        unimplemented!()
    }

    fn static_call(
        &mut self,
        _address: Address,
        _input: &[u8],
        _fuel_limit: Option<u64>,
    ) -> SyscallResult<Bytes> {
        unimplemented!("static_call")
    }

    fn destroy_account(&mut self, _address: Address) -> SyscallResult<()> {
        unimplemented!("destroy_account")
    }
}

impl<API: Host> StorageAPI for SystemContextImpl<API> {
    fn write_storage(&mut self, slot: U256, value: U256) -> SyscallResult<()> {
        self.state.storage.write_storage(slot, value);
        // Note: Storage write here can't fail, that's why we always return `Ok`
        SyscallResult::default()
    }

    fn storage(&self, slot: &U256) -> SyscallResult<U256> {
        if let Some(value) = self.state.storage.storage(slot) {
            return SyscallResult::new(*value, 0, 0, ExitCode::Ok);
        };
        debug_log!("a missing storage slot detected at: {}", slot);
        // We return here a `MissingStorageSlot`, but this error should be at user-level, because
        // an attacker might intentionally pass incorrect params into the function
        SyscallResult::new(U256::ZERO, 0, 0, ExitCode::MissingStorageSlot)
    }
}

impl<API: Host> SystemAPI for SystemContextImpl<API> {
    fn take_interruption_outcome(&mut self) -> Option<RuntimeInterruptionOutcomeV1> {
        self.state.interruption_outcome.take()
    }

    fn insert_interruption_income(
        &mut self,
        code_hash: B256,
        input: Cow<'_, [u8]>,
        fuel_limit: Option<u64>,
        state: u32,
    ) {
        let input = match input {
            Cow::Borrowed(input) => Bytes::copy_from_slice(input),
            Cow::Owned(input) => Bytes::from(input),
        };
        let input_offset = input.as_ptr() as usize;
        let syscall_params = SyscallInvocationParams {
            code_hash,
            input: input_offset..(input_offset + input.len()),
            fuel_limit: fuel_limit.unwrap_or(u64::MAX),
            state,
            fuel16_ptr: 0,
        };
        _ = self.interruption.insert(request(syscall_params));
        // We must save input, otherwise it will be destructed (we store it inside
        //  the recoverable state, the one we don't free)
        _ = self.state.intermediary_input.insert(input);
    }

    fn unique_key(&self) -> u32 {
        self.state.unique_key
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn answered_in_place(&mut self) -> Option<RuntimeInterruptionOutcomeV1> {
        let (params, bytes) = self.take_request();
        match self.native_sdk.answer(params, bytes) {
            Ok(outcome) => Some(outcome),
            Err((params, bytes)) => {
                self.interruption = Some(params);
                self.state.intermediary_input = Some(bytes);
                None
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn slot_in_place(&mut self, slot: U256, value: Option<U256>) -> Option<(U256, u64)> {
        self.native_sdk.slot(slot, value)
    }

    fn write_contract_metadata(&mut self, metadata: Bytes) {
        _ = self.metadata.insert(metadata);
    }

    fn contract_metadata(&self) -> Bytes {
        self.state.contract_metadata.clone()
    }

    fn transfer_value_to(&mut self, address: Address, value: U256) -> Result<(), ExitCode> {
        if self.state.context.contract_is_static() {
            return Err(ExitCode::StateChangeDuringStaticCall);
        }
        // Deduct current contract balance to make sure we have enough balance
        // let new_balance = self
        //     .state
        //     .balance
        //     .checked_sub(value)
        //     .ok_or(ExitCode::InsufficientBalance)?;
        // self.state.balance = new_balance;
        // Record list of transfers made during execution
        let transfers = self.state.transfers.get_or_insert_with(Vec::new);
        transfers.push((address, value));
        Ok(())
    }
}

/// The carrier for a runtime that is compiled into the program which executes the block: what `new`
/// and `finalize` do, with structures in place of encoded bytes and without a collection.
#[cfg(not(target_arch = "wasm32"))]
impl<API: Host> SystemContextImpl<API> {
    /// Starts a frame.
    pub fn start(
        native_sdk: API,
        metadata: Bytes,
        input: Bytes,
        context: crate::SharedContextInputV1,
    ) -> Self {
        Self {
            native_sdk,
            state: HeldState::from(state::RecoverableState::start(metadata, input, context)),
            interruption: None,
            metadata: None,
        }
    }

    /// Goes on with the frame that waited last.
    pub fn resume(native_sdk: API, outcome: RuntimeInterruptionOutcomeV1) -> Self {
        let mut state = state::RecoverableState::recover();
        state.intermediary_input = None;
        state.interruption_outcome = Some(outcome);
        Self {
            native_sdk,
            state,
            interruption: None,
            metadata: None,
        }
    }

    /// What the runtime charges its fuel to.
    pub fn native_sdk(&self) -> &API {
        &self.native_sdk
    }

    /// The request that a run has ended with. Its `input` is a range of the bytes beside it.
    ///
    /// From then on `finalize` has none to write: it takes the address of the bytes, which is gone.
    ///
    /// # Panics
    ///
    /// The run has made none.
    pub fn take_request(&mut self) -> (SyscallInvocationParams, Bytes) {
        let request = self.interruption.take();
        let mut params = request.expect("a run that ends with a request has made one");
        let bytes = self.state.intermediary_input.take();
        let bytes = bytes.expect("a request keeps its bytes");
        // It names all of them, by their address, which means nothing to the caller.
        params.input = 0..bytes.len();
        (params, bytes)
    }

    /// Leaves the frame waiting for the answer to its request, which [`Self::resume`] brings.
    pub fn wait(self) {
        self.state.remember();
    }

    /// Ends the frame.
    pub fn end(self, result: Result<(), ExitCode>) -> RuntimeExecutionOutcomeV1 {
        let state = self.state;
        let (storage, logs, touched_storage_slots) = state.storage.into_diff();
        RuntimeExecutionOutcomeV1 {
            exit_code: result.err().unwrap_or(ExitCode::Ok),
            output: state.output.into(),
            storage: Some(storage),
            logs,
            new_metadata: self.metadata,
            touched_storage_slots: Some(touched_storage_slots),
            transfers: state.transfers,
        }
    }
}

/// A request until the run ends. The Wasm encodes it at once and is deployed, so it keeps that; every
/// other build has the structure.
#[cfg(target_arch = "wasm32")]
type Request = Bytes;
#[cfg(not(target_arch = "wasm32"))]
type Request = SyscallInvocationParams;

// The order of the functions in the Wasm, and with it the bytes, is another where the compiler
// decides this.
#[cfg(target_arch = "wasm32")]
#[inline(always)]
fn request(params: SyscallInvocationParams) -> Request {
    params.encode().into()
}
#[cfg(not(target_arch = "wasm32"))]
fn request(params: SyscallInvocationParams) -> Request {
    params
}

#[cfg(target_arch = "wasm32")]
fn encoded(request: &Request) -> &[u8] {
    request
}
#[cfg(not(target_arch = "wasm32"))]
fn encoded(request: &Request) -> Vec<u8> {
    request.encode()
}

/// What a system runtime asks of its host while it runs. `new` and `finalize` carry the rest.
pub trait Host {
    /// Charges the frame.
    ///
    /// # Panics
    ///
    /// It ends the program where the frame has not so much fuel.
    fn charge_fuel(&self, fuel: u64);

    /// The fuel that is left.
    fn fuel(&self) -> u64;

    /// Answers a request while the runtime waits, or gives it back. `params.input` is a range of `bytes`.
    #[cfg(not(target_arch = "wasm32"))]
    fn answer(
        &self,
        params: SyscallInvocationParams,
        bytes: Bytes,
    ) -> Result<RuntimeInterruptionOutcomeV1, (SyscallInvocationParams, Bytes)> {
        Err((params, bytes))
    }

    /// See [`SystemAPI::slot_in_place`].
    #[cfg(not(target_arch = "wasm32"))]
    fn slot(&self, _slot: U256, _value: Option<U256>) -> Option<(U256, u64)> {
        None
    }
}

impl<API: NativeAPI + CryptoAPI> Host for API {
    #[inline(always)]
    fn charge_fuel(&self, fuel: u64) {
        NativeAPI::charge_fuel(self, fuel);
    }

    #[inline(always)]
    fn fuel(&self) -> u64 {
        NativeAPI::fuel(self)
    }
}
