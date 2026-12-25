//! The seam for a system runtime that is compiled into the program which executes the block, in
//! place of the module behind [`crate::RuntimeExecutor`].
//!
//! The handlers of `fluentbase-revm` ask [`built_in`] for each frame of a system runtime. Here the
//! answer is always "no": a node runs the modules of the chain. A program that replaces this crate
//! with one of its own may give a runtime there.
//!
//! A built-in runtime gives the result of the chain's module or none at all. Where it cannot go on
//! it ends the program: a failed frame would be a result that the chain may not have.
use fluentbase_types::{
    system::{RuntimeExecutionOutcomeV1, RuntimeInterruptionOutcomeV1},
    Address, Bytes, SyscallInvocationParams, B256,
};

/// A frame as the runtime's entry gets it, with the shared context as a structure (`Context` is
/// `SharedContextInputV1` of the SDK, which stands on this crate).
#[derive(Debug, Clone)]
pub struct Frame<Context> {
    /// The hash that the state gives for the runtime's code at the start of this frame.
    pub code_hash: B256,
    pub is_create: bool,
    pub metadata: Bytes,
    pub input: Bytes,
    pub context: Context,
}

/// The host's answer to the request with which the frame waits.
#[derive(Debug, Clone)]
pub struct Answer {
    pub is_create: bool,
    pub outcome: RuntimeInterruptionOutcomeV1,
}

/// How a run of the runtime ended.
#[derive(Debug, Clone)]
pub enum End {
    /// The frame waits for the host. `params.input` is a range of `bytes`.
    Request {
        params: SyscallInvocationParams,
        bytes: Bytes,
    },
    /// The frame is over.
    Outcome(RuntimeExecutionOutcomeV1),
}

/// A run of the runtime: from the start of a frame or an answer to the next request or the end.
#[derive(Debug, Clone)]
pub struct Run {
    pub end: End,
    /// The fuel charged by this run alone.
    pub fuel_consumed: u64,
}

/// A runtime that keeps the state of its waiting frames itself, last in, first out.
pub trait BuiltInRuntime<Context> {
    fn start(&self, frame: Frame<Context>) -> Run;
    fn resume(&self, answer: Answer) -> Run;
}

/// No runtime.
#[derive(Debug, Clone, Copy)]
pub enum Never {}

impl<Context> BuiltInRuntime<Context> for Never {
    fn start(&self, _frame: Frame<Context>) -> Run {
        match *self {}
    }

    fn resume(&self, _answer: Answer) -> Run {
        match *self {}
    }
}

/// The built-in runtime that executes frames of the system runtime at `address` whose code has this
/// hash. A frame is asked for at its start and again at each answer, with the same two.
pub fn built_in(_address: &Address, _code_hash: B256) -> Option<Never> {
    None
}
