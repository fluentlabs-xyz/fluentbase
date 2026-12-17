//! Opt-in, root-owned interruption scheduling for admitted rWasm applications.
//!
//! The STF stays outside the guest. Every application runs at non-root depth, so the existing
//! `_resume` restriction remains in force. A yielded value owns its entire execution session;
//! consuming it is the only way to resume. No caller-supplied call identifier is accepted.
//!
//! This API does not change `RuntimeExecutor`, its thread-local default, the import ABI, or the
//! legacy REVM driver. Code/state admission, syscall authorization, pricing and journal checkpoints
//! remain the responsibility of the STF. In particular, a code preimage is not storage authority.
pub use crate::executor::ExecutionResult as InvocationResult;
use crate::{
    executor::{RuntimeExecutor, RuntimeFactoryExecutor},
    module_factory::ModuleFactory,
    runtime::ExecutionMode,
    RuntimeContext,
};
use fluentbase_types::{
    bincode, import_linker_v1_preview, keccak256, Address, BytecodeOrHash, Bytes, ExitCode,
    SyscallInvocationParams, B256, CALL_STACK_LIMIT, RWASM_MAX_CODE_SIZE, STATE_DEPLOY, STATE_MAIN,
};
use rwasm::{RwasmModule, RwasmModuleInner};
use std::{fmt, vec::Vec};

/// Supplies canonical code bytes admitted by the chain's compiler/admission policy.
///
/// Nodes can read these from their database; provers must use authenticated witnesses. Successful
/// hash verification authenticates bytes, but does not replace compiler/admission validation.
/// Return `None` for an unavailable preimage; return an error for a failed database/witness read.
pub trait CodePreimages {
    type Error;

    fn code_by_hash(&mut self, hash: B256) -> Result<Option<Bytes>, Self::Error>;
}

impl<F, E> CodePreimages for F
where
    F: FnMut(B256) -> Result<Option<Bytes>, E>,
{
    type Error = E;

    fn code_by_hash(&mut self, hash: B256) -> Result<Option<Bytes>, E> {
        self(hash)
    }
}

/// A resolution failure aborts this owned session, releasing all suspended stores.
#[derive(Debug)]
pub enum SessionError<E> {
    Resolver(E),
    MissingCode(B256),
    CodeHashMismatch { expected: B256, actual: B256 },
    CodeTooLarge,
    MalformedCode,
    Execution(ExitCode),
}

impl<E: fmt::Display> fmt::Display for SessionError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolver(error) => write!(f, "code preimage resolution failed: {error}"),
            Self::MissingCode(hash) => write!(f, "missing code preimage: {hash}"),
            Self::CodeHashMismatch { expected, actual } => {
                write!(
                    f,
                    "code preimage hash mismatch: expected {expected}, got {actual}"
                )
            }
            Self::CodeTooLarge => f.write_str("application code exceeds the admission size limit"),
            Self::MalformedCode => f.write_str("malformed rWasm application code"),
            Self::Execution(error) => write!(f, "interruption session failed: {error}"),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for SessionError<E> {}

/// A request copied from a live suspended frame, after validating its memory range.
#[derive(Clone, Debug)]
pub struct ExecRequest {
    /// Code currently executing; useful for the STF's authorization policy.
    pub caller_code_hash: B256,
    /// Requested application hash or reserved host syscall ID. The STF classifies this target.
    pub target: B256,
    pub input: Bytes,
    pub fuel_limit: u64,
    pub state: u32,
    /// Application depth; the first application is depth one, the Rust STF is the root.
    pub depth: u32,
}

/// Trusted STF response to a yielded request. Positive statuses (continuation IDs) are rejected.
#[derive(Debug, Default)]
pub struct HostResponse {
    pub output: Vec<u8>,
    pub exit_code: i32,
    pub fuel_consumed: u64,
    pub fuel_refunded: i64,
}

impl HostResponse {
    pub fn new(
        exit_code: ExitCode,
        output: Vec<u8>,
        fuel_consumed: u64,
        fuel_refunded: i64,
    ) -> Self {
        Self {
            output,
            exit_code: exit_code.into_i32(),
            fuel_consumed,
            fuel_refunded,
        }
    }
}

/// State transitions exposed to the STF. None of the continuation owners implement `Clone`.
pub enum ExecutionStep {
    Finished(InvocationResult),
    Yielded(SuspendedExecution),
    /// A nested application returned. Settle its journal checkpoint before `resume_parent`.
    Returned(ReturnedExecution),
}

impl fmt::Debug for ExecutionStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finished(result) => f.debug_tuple("Finished").field(result).finish(),
            Self::Yielded(value) => f.debug_tuple("Yielded").field(&value.request).finish(),
            Self::Returned(value) => f.debug_tuple("Returned").field(&value.result).finish(),
        }
    }
}

/// Independent runtime stores and authenticated modules for one root execution.
///
/// Suspensions own this session by value. Dropping any continuation cancels the entire session;
/// it never clears or borrows the legacy thread-local executor's transaction state.
pub struct RootExecutionSession {
    executor: RuntimeFactoryExecutor,
}

impl Default for RootExecutionSession {
    fn default() -> Self {
        Self::new()
    }
}

impl RootExecutionSession {
    pub fn new() -> Self {
        let mut executor = RuntimeFactoryExecutor::new(import_linker_v1_preview());
        executor.module_factory = ModuleFactory::new_isolated();
        Self { executor }
    }

    /// Limits simultaneous application memory, including suspended parents.
    pub fn with_memory_limit(mut self, bytes: u64) -> Self {
        self.executor.max_in_flight_memory_bytes = bytes;
        self
    }

    /// Resolves an admitted application and runs it until it finishes or yields.
    ///
    /// This does not execute privileged system runtimes, resolve account ownership, or perform an
    /// Ethereum CALL. Those operations still go through the STF/REVM's authorized routing.
    pub fn start<R: CodePreimages>(
        mut self,
        resolver: &mut R,
        hash: B256,
        input: Bytes,
        fuel_limit: u64,
        state: u32,
    ) -> Result<ExecutionStep, SessionError<R::Error>> {
        let active =
            Invocation::new(hash, fuel_limit, state, 1).map_err(SessionError::Execution)?;
        let code = self.resolve(resolver, hash)?;
        let result = self.executor.execute(code, active.context(input));
        Running {
            session: self,
            active,
            parents: Vec::new(),
        }
        .advance(result)
        .map_err(SessionError::Execution)
    }

    fn resolve<R: CodePreimages>(
        &mut self,
        resolver: &mut R,
        hash: B256,
    ) -> Result<BytecodeOrHash, SessionError<R::Error>> {
        let module = if let Some(module) = self
            .executor
            .module_factory
            .get_module_or_init(BytecodeOrHash::Hash(hash))
        {
            module
        } else {
            // Resolution happens while no VM is executing and no runtime store is borrowed.
            let raw = resolver
                .code_by_hash(hash)
                .map_err(SessionError::Resolver)?
                .ok_or(SessionError::MissingCode(hash))?;
            if raw.len() > RWASM_MAX_CODE_SIZE {
                return Err(SessionError::CodeTooLarge);
            }
            let actual = keccak256(&raw);
            if actual != hash {
                return Err(SessionError::CodeHashMismatch {
                    expected: hash,
                    actual,
                });
            }
            // Bound decoder allocations as well as serialized bytes. This is encoding validation;
            // the provider must supply code already admitted by the chain's compilation policy.
            let (inner, used): (RwasmModuleInner, usize) = bincode::decode_from_slice(
                &raw,
                bincode::config::legacy().with_limit::<{ RWASM_MAX_CODE_SIZE * 16 }>(),
            )
            .map_err(|_| SessionError::MalformedCode)?;
            if used != raw.len() {
                return Err(SessionError::MalformedCode);
            }
            let module: RwasmModule = inner.into();
            module
        };
        // A hash never grants system-runtime privileges. Raw application invocations always use
        // contract mode, even when their bytes equal those of a privileged runtime account.
        Ok(BytecodeOrHash::Bytecode {
            bytecode: module,
            hash,
            address: Address::ZERO,
        })
    }
}

struct Invocation {
    hash: B256,
    limit: u64,
    spent: u64,
    refunded: i64,
    state: u32,
    depth: u32,
}

impl Invocation {
    fn new(hash: B256, limit: u64, state: u32, depth: u32) -> Result<Self, ExitCode> {
        if !matches!(state, STATE_MAIN | STATE_DEPLOY) {
            return Err(ExitCode::MalformedBuiltinParams);
        }
        Ok(Self {
            hash,
            limit,
            spent: 0,
            refunded: 0,
            state,
            depth,
        })
    }

    fn context(&self, input: Bytes) -> RuntimeContext {
        RuntimeContext::default()
            .with_input(input)
            .with_fuel_limit(self.limit)
            .with_state(self.state)
            .with_call_depth(self.depth)
    }

    fn charge(&mut self, consumed: u64, refunded: i64) -> Result<(), ExitCode> {
        let spent = self
            .spent
            .checked_add(consumed)
            .filter(|value| *value <= self.limit)
            .ok_or(ExitCode::OutOfFuel)?;
        let refunded = self
            .refunded
            .checked_add(refunded)
            .ok_or(ExitCode::IntegerOverflow)?;
        self.spent = spent;
        self.refunded = refunded;
        Ok(())
    }
}

struct Pending {
    call_id: u32,
    params: SyscallInvocationParams,
    invocation: Invocation,
}

struct Running {
    session: RootExecutionSession,
    active: Invocation,
    parents: Vec<Pending>,
}

impl Running {
    fn advance(mut self, mut result: InvocationResult) -> Result<ExecutionStep, ExitCode> {
        self.active
            .charge(result.fuel_consumed, result.fuel_refunded)?;
        if result.exit_code > 0 {
            let call_id = result.exit_code as u32;
            let (params, used): (SyscallInvocationParams, usize) =
                bincode::decode_from_slice(&result.output, bincode::config::legacy())
                    .map_err(|_| ExitCode::MalformedBuiltinParams)?;
            if used != result.output.len()
                || params.fuel_limit > self.active.limit - self.active.spent
            {
                return Err(ExitCode::MalformedBuiltinParams);
            }
            let length = params
                .input
                .end
                .checked_sub(params.input.start)
                .ok_or(ExitCode::MemoryOutOfBounds)?;
            let runtime = self
                .session
                .executor
                .recoverable_runtimes
                .get_mut(&call_id)
                .ok_or(ExitCode::UnknownError)?;
            let ExecutionMode::Contract(runtime) = &mut **runtime else {
                return Err(ExitCode::MalformedBuiltinParams);
            };
            let input = runtime
                .memory_read_into_vec(params.input.start, length)
                .map_err(ExitCode::from)?;
            let request = ExecRequest {
                caller_code_hash: self.active.hash,
                target: params.code_hash,
                input: input.into(),
                fuel_limit: params.fuel_limit,
                state: params.state,
                depth: self.active.depth,
            };
            return Ok(ExecutionStep::Yielded(SuspendedExecution {
                running: self,
                call_id,
                params,
                request,
            }));
        }
        result.fuel_consumed = self.active.spent;
        result.fuel_refunded = self.active.refunded;
        if let Some(parent) = self.parents.pop() {
            let child_code_hash = self.active.hash;
            Ok(ExecutionStep::Returned(ReturnedExecution {
                running: self,
                parent,
                result,
                child_code_hash,
            }))
        } else {
            Ok(ExecutionStep::Finished(result))
        }
    }
}

/// Root-owned capability to service one request. It cannot be forged, cloned or used with another
/// session: the runtime and all suspended parent frames are private fields of this value.
pub struct SuspendedExecution {
    running: Running,
    call_id: u32,
    params: SyscallInvocationParams,
    request: ExecRequest,
}

impl SuspendedExecution {
    pub fn request(&self) -> &ExecRequest {
        &self.request
    }

    /// Completes a host operation, then runs the caller until its next interruption or return.
    pub fn resume(mut self, response: HostResponse) -> Result<ExecutionStep, ExitCode> {
        if response.exit_code > 0 || response.fuel_consumed > self.params.fuel_limit {
            return Err(ExitCode::MalformedBuiltinParams);
        }
        self.running
            .active
            .charge(response.fuel_consumed, response.fuel_refunded)?;
        let result = self.running.session.executor.resume(
            self.call_id,
            response.output,
            self.params.fuel16_ptr,
            response.fuel_consumed,
            response.fuel_refunded,
            response.exit_code,
        );
        self.running.advance(result)
    }

    /// Executes the requested hash as another admitted application.
    ///
    /// The STF must authorize the target and open its journal checkpoint before calling this.
    /// `Returned` is always emitted for that child, including early out-of-fuel/depth failures,
    /// so the STF can settle the checkpoint before resuming the parent. This is not an Ethereum
    /// CALL and does not change storage/account authority by itself.
    pub fn call<R: CodePreimages>(
        mut self,
        resolver: &mut R,
    ) -> Result<ExecutionStep, SessionError<R::Error>> {
        let child = Invocation::new(
            self.params.code_hash,
            self.params.fuel_limit,
            self.params.state,
            self.running
                .active
                .depth
                .checked_add(1)
                .ok_or(SessionError::Execution(ExitCode::CallDepthOverflow))?,
        )
        .map_err(SessionError::Execution)?;
        let code = if self.running.active.depth < CALL_STACK_LIMIT && child.limit > 0 {
            Some(self.running.session.resolve(resolver, child.hash)?)
        } else {
            None
        };
        let parent = Pending {
            call_id: self.call_id,
            params: self.params,
            invocation: self.running.active,
        };
        let result = if self.request.depth >= CALL_STACK_LIMIT {
            InvocationResult {
                exit_code: ExitCode::CallDepthOverflow.into_i32(),
                fuel_consumed: child.limit,
                ..Default::default()
            }
        } else if let Some(code) = code {
            self.running
                .session
                .executor
                .execute(code, child.context(self.request.input))
        } else {
            InvocationResult {
                exit_code: ExitCode::OutOfFuel.into_i32(),
                ..Default::default()
            }
        };
        self.running.parents.push(parent);
        self.running.active = child;
        self.running
            .advance(result)
            .map_err(SessionError::Execution)
    }
}

/// A child has finished but its parent remains suspended. The root must commit/revert the child's
/// journal checkpoint before consuming this value with `resume_parent`.
pub struct ReturnedExecution {
    running: Running,
    parent: Pending,
    result: InvocationResult,
    child_code_hash: B256,
}

impl ReturnedExecution {
    pub fn result(&self) -> &InvocationResult {
        &self.result
    }
    pub fn child_code_hash(&self) -> B256 {
        self.child_code_hash
    }

    pub fn resume_parent(mut self) -> Result<ExecutionStep, ExitCode> {
        self.running.active = self.parent.invocation;
        self.running
            .active
            .charge(self.result.fuel_consumed, self.result.fuel_refunded)?;
        let result = self.running.session.executor.resume(
            self.parent.call_id,
            self.result.output,
            self.parent.params.fuel16_ptr,
            self.result.fuel_consumed,
            self.result.fuel_refunded,
            self.result.exit_code,
        );
        self.running.advance(result)
    }
}

#[cfg(test)]
mod tests;
