//! System runtimes: the privileged programs of the chain, which every call of theirs shares.
//!
//! The key difference from `ContractRuntime` is that system runtimes:
//! - may be reused across multiple calls (instance caching),
//! - signal "soft exits" via *returned output* rather than trapping/unwinding.
//!
//! ## What runs
//!
//! The module that the chain stores, on rWasm's interpreter. With the feature `wasmtime` the Wasm
//! that the module was compiled from runs in its place, on Wasmtime, where it is the same program:
//! see [`wasmtime_program`].
//!
//! ## Fuel metering modes
//!
//! The module says which of the two its address has:
//!
//! 1. **Self-metering**: The contract manages fuel internally by calling the `_charge_fuel` syscall,
//!    and the module charges nothing. This is used by runtimes like EVM_RUNTIME that have their own
//!    gas accounting.
//!
//! 2. **Engine-metered**: The module charges for its operators. This is used by precompiles that
//!    don't self-meter: NITRO_VERIFIER, WASM_RUNTIME, WEBAUTHN_VERIFIER.
//!
//! ## Why "return output" instead of trapping?
//! Some system runtimes intentionally avoid `trap` / `halt` paths because they do not always unwind
//! the stack in the desired way for this environment. Instead, they return an output buffer where
//! the first 4 bytes are the little-endian `exit_code`, and the remaining bytes are the payload.
//!
//! ## Caching model
//! `RUNTIMES` caches, per thread and by code hash and address, what a system runtime runs as,
//! together with its instance.
//!
//! The instance is reused, so the `RuntimeContext` is swapped in/out on every call.
//!
//! An abnormal exit (trap, out of fuel, non-`Ok` exit code) drops the instance, because its memory
//! can no longer be trusted, but keeps the program. The next call then only instantiates: nothing
//! charges the caller for a reload, so a reload must not repeat a compilation. Where Wasmtime
//! makes no instance, at the first load or at a reload, the module is the program from then on.

use super::{run_result, trap_of};
use crate::{
    metrics::{self, BackendLabel},
    syscall_handler::runtime_syscall_handler,
    RuntimeContext,
};
use alloc::{rc::Rc, sync::Arc};
use core::{cell::RefCell, mem::take};
use fluentbase_types::{entry_with_status, Address, ExitCode, HashMap, B256, STATE_MAIN};
#[cfg(all(feature = "wasmtime", not(test)))]
use rwasm::wasmtime::compile_wasmtime_module_cached;
use rwasm::{
    v2::{Instance, InstanceConfig, Module, Outcome},
    StoreTr, TrapCode, UntypedValue,
};
#[cfg(feature = "wasmtime")]
use rwasm::{
    wasmtime::{WasmtimeExecutor, WasmtimeModule},
    CompilationConfig, Value,
};
#[cfg(all(feature = "wasmtime", test))]
use tests::compile_wasmtime_module_cached;

/// A system runtime at work for one frame.
pub struct SystemRuntime {
    /// The instance, which other frames use before and after this one.
    machine: Rc<RefCell<Machine>>,

    /// Per-call execution context.
    ///
    /// This context is swapped into the cached instance before execution and swapped back after,
    /// so that a single instance can serve multiple contract calls sequentially.
    ctx: RuntimeContext,

    /// Used to evict this exact instance after abnormal exits.
    key: RuntimeKey,

    module: Arc<Module>,
}

/// What an instance is kept by. The hash is that of the stored module, so it stands for everything
/// that the module was compiled with; no two addresses share the memory of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RuntimeKey {
    code_hash: B256,
    address: Address,
}

/// What a system runtime runs as in this process.
#[derive(Clone)]
enum Program {
    Module(Arc<Module>),
    #[cfg(feature = "wasmtime")]
    Wasmtime(WasmtimeModule),
}

/// An instance of a [`Program`].
enum Machine {
    Module(Box<Instance<RuntimeContext>>),
    #[cfg(feature = "wasmtime")]
    Wasmtime(Box<WasmtimeExecutor<RuntimeContext>>),
}

struct CachedRuntime {
    /// Outlives the instance, so that replacing an evicted instance does not compile again.
    program: Program,
    /// `None` after an abnormal exit evicted the instance; the next call instantiates a new one.
    machine: Option<Rc<RefCell<Machine>>>,
}

thread_local! {
    /// We keep this thread-local because instances are not generally inexpensive to share across
    /// threads without careful synchronization, and because per-thread reuse is often enough.
    static RUNTIMES: RefCell<HashMap<RuntimeKey, CachedRuntime>> = RefCell::new(HashMap::new());
}

impl Program {
    /// What the runtime at `key.address` is to run as.
    fn of(module: &Arc<Module>, key: RuntimeKey) -> Self {
        #[cfg(feature = "wasmtime")]
        match wasmtime_program(module, key) {
            Ok(program) => return Self::Wasmtime(program),
            Err(reason) => warn_of_the_interpreter(key, &reason),
        }
        #[cfg(not(feature = "wasmtime"))]
        let _ = key;
        Self::Module(module.clone())
    }

    /// Makes an instance, and gives it with the program that it is of: `module` itself where
    /// Wasmtime makes none. That can be the trouble of this machine alone, such as memory that it
    /// cannot map, so it must not become a result of the frame.
    fn instantiate(
        self,
        module: &Arc<Module>,
        key: RuntimeKey,
    ) -> Result<(Self, Machine), TrapCode> {
        #[cfg(feature = "wasmtime")]
        if let Self::Wasmtime(program) = self {
            match instantiate_wasmtime(&program) {
                Ok(executor) => {
                    let machine = Machine::Wasmtime(Box::new(executor));
                    return Ok((Self::Wasmtime(program), machine));
                }
                Err(error) => {
                    let reason = format!("Wasmtime does not instantiate its source: {error}");
                    warn_of_the_interpreter(key, &reason);
                }
            }
        }
        #[cfg(not(feature = "wasmtime"))]
        let _ = key;
        let config = InstanceConfig {
            is_lasting: true,
            ..InstanceConfig::default()
        };
        let context = RuntimeContext::default();
        let instance =
            Instance::with_config(module.clone(), context, runtime_syscall_handler, config)
                .map_err(trap_of)?;
        let machine = Machine::Module(Box::new(instance));
        Ok((Self::Module(module.clone()), machine))
    }

    fn backend(&self) -> BackendLabel {
        match self {
            Self::Module(_) => BackendLabel::Rwasm,
            #[cfg(feature = "wasmtime")]
            Self::Wasmtime(_) => BackendLabel::Wasmtime,
        }
    }
}

impl Machine {
    fn store(&self) -> &dyn StoreTr<RuntimeContext> {
        match self {
            Self::Module(instance) => &**instance,
            #[cfg(feature = "wasmtime")]
            Self::Wasmtime(executor) => &**executor,
        }
    }

    fn store_mut(&mut self) -> &mut dyn StoreTr<RuntimeContext> {
        match self {
            Self::Module(instance) => &mut **instance,
            #[cfg(feature = "wasmtime")]
            Self::Wasmtime(executor) => &mut **executor,
        }
    }

    /// Runs the function that serves `state`, which is that of `entry` in the module, and gives the
    /// status that it returned: zero where it ended by a call of `_exit`.
    fn run(&mut self, state: u32, entry: usize) -> Result<i32, TrapCode> {
        // Rust generates a C-style `main(argc: i32, argv: i32) -> i32` signature for wasm targets
        // when `main` returns `i32`. Even in `no_std`, the toolchain follows the traditional C/WASI
        // ABI convention where `argc` and `argv` are passed as 32-bit values (wasm pointers).
        //
        // We do not use command-line arguments in this environment, so we pass `0, 0` as dummy
        // values. The generated shim ignores them unless argument handling is explicitly
        // implemented.
        //
        // https://reviews.llvm.org/D70700
        let params = if state == STATE_MAIN { 2 } else { 0 };
        match self {
            Self::Module(instance) => {
                let params = &[UntypedValue::from(0i32); 2][..params];
                let mut status = [UntypedValue::from(0i32)];
                match run_result(instance.execute(entry, params, &mut status))? {
                    Outcome::Ended => Ok(status[0].as_i32()),
                    // a system runtime asks for an interruption by its status; it cannot be left in
                    // the middle, since the next frame needs the instance
                    Outcome::Paused => Err(TrapCode::InterruptionCalled),
                }
            }
            #[cfg(feature = "wasmtime")]
            Self::Wasmtime(executor) => {
                let params = &[Value::I32(0), Value::I32(0)][..params];
                let mut status = [Value::I32(0)];
                executor.execute(fluentbase_types::entry_name(entry), params, &mut status)?;
                Ok(status[0].i32().unwrap_or_default())
            }
        }
    }
}

impl SystemRuntime {
    /// Clears the per-thread cache of runtimes.
    ///
    /// Useful in tests or when a process needs to drop cached instances (e.g. after an upgrade).
    pub fn reset_cached_runtimes() {
        RUNTIMES.with_borrow_mut(|runtimes| runtimes.clear());
    }

    /// Drops the cached instance after an abnormal exit and keeps its program.
    fn evict_instance(&self, reason: &'static str) {
        RUNTIMES.with_borrow_mut(|runtimes| {
            if let Some(cached) = runtimes.get_mut(&self.key) {
                cached.machine = None;
                metrics::record_system_runtime_cache_invalidation(cached.program.backend(), reason);
            }
        });
    }

    /// Takes the runtime of `module`, whose hash is `code_hash`, for one call at `address`.
    ///
    /// The instance is that of the thread's cache, or a new one that goes there.
    ///
    /// # Errors
    ///
    /// The module cannot be instantiated; nothing is cached then.
    pub fn new(
        module: Arc<Module>,
        code_hash: B256,
        address: Address,
        ctx: RuntimeContext,
    ) -> Result<Self, TrapCode> {
        let key = RuntimeKey { code_hash, address };
        let machine = RUNTIMES.with_borrow_mut(|runtimes| {
            let program = match runtimes.get(&key) {
                Some(CachedRuntime {
                    program,
                    machine: Some(machine),
                }) => {
                    metrics::record_system_runtime_cache_lookup(program.backend(), true);
                    return Ok(machine.clone());
                }
                Some(evicted) => evicted.program.clone(),
                None => Program::of(&module, key),
            };
            let (program, machine) = program.instantiate(&module, key)?;
            metrics::record_system_runtime_cache_lookup(program.backend(), false);
            let machine = Rc::new(RefCell::new(machine));
            let cached = CachedRuntime {
                program,
                machine: Some(machine.clone()),
            };
            runtimes.insert(key, cached);
            Ok(machine)
        })?;

        Ok(Self {
            machine,
            ctx,
            key,
            module,
        })
    }

    /// Executes the system runtime entrypoint and updates `self.ctx.execution_result`.
    ///
    /// Execution uses the cached instance. Before calling into it, we swap `self.ctx` in to ensure
    /// syscalls and state access refer to the correct context.
    ///
    /// ## Error handling model
    /// - If the engine traps unexpectedly, we **do not propagate** the trap outward as fatal.
    ///   Instead, we evict this instance, mark `UnexpectedFatalExecutionFailure` in
    ///   `execution_result` and return [`Outcome::Ended`]; the REVM boundary
    ///   (`process_execution_result`) turns that code into a deterministic frame halt.
    /// - So ends also a call in a state for which the runtime has no function, or one that returns
    ///   no status. Nothing runs then.
    /// - Normal completion is signaled by output where the first 4 bytes are LE `exit_code`.
    /// - Interruption is requested by returning `ExitCode::InterruptionCalled` in that header, and
    ///   comes out as [`Outcome::Paused`].
    pub fn execute(&mut self) -> Result<Outcome, TrapCode> {
        let mut machine = self.machine.borrow_mut();
        let state = self.ctx.state;

        // The instance is reused, so we must reset fuel for each new call.
        machine.store_mut().reset_fuel(self.ctx.fuel_limit);

        let Some(entry) = entry_with_status(&self.module, state) else {
            eprintln!(
                "runtime: system runtime {} has no function for state {state} (investigate)",
                self.key.address
            );
            self.ctx.execution_result.exit_code =
                ExitCode::UnexpectedFatalExecutionFailure.into_i32();
            return Ok(Outcome::Ended);
        };

        // Rewrite runtime context before each call, since we reuse the same instance across
        // multiple calls. We must replace whatever context was left from the previous call.
        //
        // Safety: Calls into a cached runtime must be strictly sequential. No reentrancy or
        // overlapping calls are allowed because we swap a single `RuntimeContext` in/out.
        core::mem::swap(machine.store_mut().data_mut(), &mut self.ctx);
        let result = machine.run(state, entry);
        // Always swap back immediately after the call, so we keep `self.ctx` authoritative.
        core::mem::swap(machine.store_mut().data_mut(), &mut self.ctx);

        // The application can return trap code though exit code, we should handle such cases as well
        if self.ctx.execution_result.exit_code != ExitCode::Ok.into_i32() {
            // If panic happens, then we can only forward into output
            if self.ctx.execution_result.exit_code == ExitCode::Panic.into_i32() {
                eprintln!(
                    "WARN: system execution panicked: {} (investigate)",
                    core::str::from_utf8(&self.ctx.execution_result.output)
                        .unwrap_or("unable to decode UTF-8 panic message")
                );
            }
            // We assume any not `Ok` error can happen, for example, due to OOM (because our EVM runtime is limited with 64mB only),
            // but we should handle it gracefully if it happens. When it happens, we have a corrupted state: stack and memory.
            // Ideally, we should terminate the latest frame and expect the caller to continue its execution because we can free
            // resources we consumed. But here we just terminate the runtime entirely. It means that all previous calls
            // will fail because they lose their state. It's the best here because we automatically terminate all nested
            // execution to avoid potential memory or stack access violations.
            self.evict_instance("exit_code");
            // We return `Ok` here because the exit code is already set
            return Ok(Outcome::Ended);
        }

        let exit_code = match result {
            Ok(exit_code) => exit_code,
            // The trap `OutOfFuel` is expected for engine-metered precompiles when fuel is exhausted.
            Err(TrapCode::OutOfFuel) => {
                // This case is tricky, because if it happens, then we might have corrupted stack and
                // uncleaned memory. Since we can't handle it gracefully, then we can only reset the existing
                // runtime to make sure memory and stack are clean. The caller loses only the gas it
                // forwarded, which can be next to nothing, so the reset has to stay cheap: the
                // eviction drops the instance and keeps the program.
                self.evict_instance("out_of_fuel");
                // Forward the `OutOfFuel` trap to the outer executor, so it can handle it gracefully.
                return Err(TrapCode::OutOfFuel);
            }
            // Treat any other trap as an unexpected fatal failure and degrade into a safe error code.
            // This avoids propagating a raw trap across the execution boundary.
            Err(trap_code) => {
                self.evict_instance("unexpected_trap");
                eprintln!(
                    "runtime: unexpected trap inside system runtime: {:?} ({}) (investigate)",
                    trap_code, trap_code,
                );
                self.ctx.execution_result.exit_code =
                    ExitCode::UnexpectedFatalExecutionFailure.into_i32();
                return Ok(Outcome::Ended);
            }
        };
        self.ctx.execution_result.exit_code = exit_code;

        // Safety: `InterruptionCalled` is expected only from trusted system runtimes.
        // Untrusted contracts might use the same numeric code but will not be executed here.
        if exit_code == ExitCode::InterruptionCalled.into_i32() {
            // Move output into return_data. For system runtimes we don't expose a dedicated
            // "interrupt params" ABI, so we treat the returned output payload as the interruption
            // parameters.
            self.ctx.execution_result.return_data = take(&mut self.ctx.execution_result.output);
            assert!(
                !self.ctx.execution_result.return_data.is_empty(),
                "runtime: interruption payload must not be empty"
            );
            return Ok(Outcome::Paused);
        }

        Ok(Outcome::Ended)
    }

    /// Resumes execution after an interruption.
    ///
    /// System runtimes do not support "native" resumable interruptions internally in the same way
    /// as contract runtimes. Therefore, resume currently re-enters `execute()` after clearing any
    /// stale output.
    ///
    /// Note: `exit_code` and `fuel_consumed` are intentionally ignored here because fuel metering
    /// is handled by `RuntimeContext`, and exit codes are encoded in returned output.
    pub fn resume(&mut self, _exit_code: i32, _fuel_consumed: u64) -> Result<Outcome, TrapCode> {
        // Ensure the output is clear before resuming; output is used to carry interruption params.
        self.ctx.clear_output();

        // Re-enter execution. Possible scenarios:
        // 1) With return_data: current frame interruption outcome.
        // 2) Without return_data: new frame call.
        self.execute()
    }

    /// Writes bytes into the system runtime's linear memory.
    ///
    /// Bounds violations are mapped into `TrapCode::MemoryOutOfBounds`.
    pub fn memory_write(&mut self, offset: usize, data: &[u8]) -> Result<(), TrapCode> {
        let mut machine = self.machine.borrow_mut();
        machine.store_mut().memory_write(offset, data)
    }

    /// Reads bytes from the system runtime's linear memory.
    ///
    /// Bounds violations are mapped into `TrapCode::MemoryOutOfBounds`.
    pub fn memory_read(&mut self, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        let mut machine = self.machine.borrow_mut();
        machine.store_mut().memory_read(offset, buffer)
    }

    /// Returns remaining fuel if the module charges any.
    ///
    /// For self-metering runtimes, returns `None` because fuel is tracked in `RuntimeContext` via
    /// `_charge_fuel` syscall, not in the instance.
    pub fn remaining_fuel(&self) -> Option<u64> {
        if self.module.metering().is_on() {
            self.machine.borrow().store().remaining_fuel()
        } else {
            None
        }
    }

    /// Provides mutable access to the per-call runtime context.
    pub fn context_mut(&mut self) -> &mut RuntimeContext {
        &mut self.ctx
    }

    /// Provides immutable access to the per-call runtime context.
    pub fn context(&self) -> &RuntimeContext {
        &self.ctx
    }
}

#[cfg(feature = "wasmtime")]
fn warn_of_the_interpreter(key: RuntimeKey, reason: &str) {
    eprintln!(
        "WARN: system runtime {} ({}) runs on the interpreter: {reason}",
        key.address, key.code_hash
    );
}

/// The source of `module` as Wasmtime runs it, or why the module has to run itself.
///
/// The chain is made of what the stored module does, and nothing binds its source to it: an upgrade
/// contract with another compiler stores two that differ. So the source is compiled here, and what
/// runs in place of the module is what this build's compiler makes the same module of.
#[cfg(feature = "wasmtime")]
fn wasmtime_program(module: &Module, key: RuntimeKey) -> Result<WasmtimeModule, String> {
    #[cfg(test)]
    tests::SOURCE_COMPILATIONS.set(tests::SOURCE_COMPILATIONS.get() + 1);
    let source = module.source().ok_or("the module has no source")?;
    let compiled = fluentbase_types::compile_rwasm_maybe_system(&key.address, source)
        .map_err(|error| format!("its source does not compile: {error}"))?;
    if compiled.module != *module {
        return Err("its source makes another module".into());
    }
    // wasmtime meters the operators alone, which is what an installed module can charge for
    let config = CompilationConfig::default_strategy_compatible()
        .with_consume_fuel(module.metering().is_on())
        .with_builtins_consume_fuel(false)
        .with_max_allowed_memory_pages(module.memory().page_limit)
        .with_import_linker(fluentbase_types::import_linker_v1_preview());
    let program = compile_wasmtime_module_cached(config, source, key.code_hash.0)
        .map_err(|error| format!("Wasmtime does not compile its source: {error}"))?;
    let exports_memory = program
        .exports()
        .any(|export| export.ty().memory().is_some());
    // a memory that can have no page is none
    if module.memory().page_limit > 0 && !exports_memory {
        return Err("its source does not export its memory, which the host reads".into());
    }
    Ok(program)
}

#[cfg(feature = "wasmtime")]
fn instantiate_wasmtime(
    program: &WasmtimeModule,
) -> Result<WasmtimeExecutor<RuntimeContext>, String> {
    let handler = crate::syscall_handler::wasmtime_syscall_handler;
    WasmtimeExecutor::try_new(
        program.clone(),
        fluentbase_types::import_linker_v1_preview(),
        RuntimeContext::default(),
        handler,
        None,
        Some(program.max_allowed_memory_pages()),
    )
    .map_err(|error| format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use fluentbase_types::{
        admit_rwasm_maybe_system, compile_rwasm_maybe_system, PRECOMPILE_EVM_RUNTIME,
        PRECOMPILE_WASM_RUNTIME, STATE_DEPLOY,
    };

    thread_local! {
        /// How often this thread compiled the source of a stored module.
        pub(super) static SOURCE_COMPILATIONS: Cell<u32> = const { Cell::new(0) };
        /// What Wasmtime gets to compile on this thread in place of the source, for a refusal of
        /// its own: no source is known that makes the stored module and that Wasmtime refuses.
        #[cfg(feature = "wasmtime")]
        static WASMTIME_GETS: Cell<Option<&'static [u8]>> = const { Cell::new(None) };
    }

    #[cfg(feature = "wasmtime")]
    pub(super) fn compile_wasmtime_module_cached(
        config: CompilationConfig,
        source: &[u8],
        key: [u8; 32],
    ) -> Result<WasmtimeModule, rwasm::CompilationError> {
        let source = WASMTIME_GETS.get().unwrap_or(source);
        rwasm::wasmtime::compile_wasmtime_module_cached(config, source, key)
    }

    const FATAL: i32 = ExitCode::UnexpectedFatalExecutionFailure.into_i32();

    /// Returns what the first word of memory held on entry, marks it, then burns fuel in a loop.
    /// A fresh instance therefore returns 0 and a reused one returns the marker.
    const MARK_AND_SPIN: &str = r#"(module
        (memory (export "memory") 1)
        (func (export "main") (param i32 i32) (result i32)
            (local $i i32) (local $seen i32)
            (local.set $seen (i32.load (i32.const 0)))
            (i32.store (i32.const 0) (i32.const 7))
            (loop $spin
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br_if $spin (i32.lt_u (local.get $i) (i32.const 10000))))
            (local.get $seen)))"#;

    /// Both compilers take it, and no machine makes an instance: its active segment does not fit.
    const NEVER_STARTS: &str = r#"(module (memory (export "memory") 1)
        (data (i32.const 65536) "x")
        (func (export "main") (param i32 i32) (result i32) i32.const 0))"#;

    /// The module that an upgrade stores at `address` for `wat`.
    fn stored(address: Address, wat: &str) -> Arc<Module> {
        let wasm = wat::parse_str(wat).expect("test WAT must be valid");
        let module = compile_rwasm_maybe_system(&address, &wasm).unwrap().module;
        admit_rwasm_maybe_system(&address, &module).expect("test module must be admitted");
        Arc::new(module)
    }

    fn runtime(address: Address, module: &Arc<Module>, state: u32, fuel: u64) -> SystemRuntime {
        let ctx = RuntimeContext::default()
            .with_fuel_limit(fuel)
            .with_state(state);
        SystemRuntime::new(module.clone(), B256::repeat_byte(0x39), address, ctx)
            .expect("test system runtime must load")
    }

    /// `wat` as the runtime of the engine-metered address, called with this fuel.
    fn metered_runtime(wat: &str, fuel: u64) -> SystemRuntime {
        let address = PRECOMPILE_WASM_RUNTIME;
        runtime(address, &stored(address, wat), STATE_MAIN, fuel)
    }

    fn exit_code(runtime: &SystemRuntime) -> i32 {
        runtime.context().execution_result.exit_code
    }

    /// Whether the program at `key` is cached, and whether an instance of it is.
    fn cached(key: RuntimeKey) -> (bool, bool) {
        RUNTIMES.with_borrow(|runtimes| match runtimes.get(&key) {
            Some(cached) => (true, cached.machine.is_some()),
            None => (false, false),
        })
    }

    fn runs_on_the_interpreter(runtime: &SystemRuntime) -> bool {
        matches!(*runtime.machine.borrow(), Machine::Module(_))
    }

    #[test]
    fn a_state_without_a_function_that_returns_a_status_fails_the_call() {
        let main = r#"(func (export "main") (param i32 i32) (result i32) i32.const 0)"#;
        for (deploy, state, expected) in [
            (
                r#"(func (export "deploy") (result i32) i32.const 0)"#,
                STATE_DEPLOY,
                0,
            ),
            ("", STATE_DEPLOY, FATAL),
            (r#"(func (export "deploy"))"#, STATE_DEPLOY, FATAL),
            (r#"(func (export "deploy"))"#, STATE_MAIN, 0),
            ("", 7, FATAL),
        ] {
            let wat = format!(r#"(module (memory (export "memory") 1) {deploy} {main})"#);
            for address in [PRECOMPILE_EVM_RUNTIME, PRECOMPILE_WASM_RUNTIME] {
                SystemRuntime::reset_cached_runtimes();
                let mut runtime = runtime(address, &stored(address, &wat), state, 10_000);
                assert_eq!(runtime.execute(), Ok(Outcome::Ended));
                assert_eq!(exit_code(&runtime), expected, "{deploy} in state {state}");
                // nothing ran, so the instance stays, and the fuel is that of this call
                assert_eq!(cached(runtime.key), (true, true));
                if expected == FATAL && address == PRECOMPILE_WASM_RUNTIME {
                    assert_eq!(runtime.remaining_fuel(), Some(10_000));
                }
            }
        }
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn a_stored_runtime_runs_on_the_machine_of_the_build() {
        for address in [PRECOMPILE_EVM_RUNTIME, PRECOMPILE_WASM_RUNTIME] {
            SystemRuntime::reset_cached_runtimes();
            let module = stored(address, MARK_AND_SPIN);
            let mut runtime = runtime(address, &module, STATE_MAIN, 10_000_000);
            assert_eq!(
                runs_on_the_interpreter(&runtime),
                cfg!(not(feature = "wasmtime"))
            );
            assert_eq!(runtime.execute(), Ok(Outcome::Ended));
            assert_eq!(exit_code(&runtime), ExitCode::Ok.into_i32());
            let is_metered = address == PRECOMPILE_WASM_RUNTIME;
            assert_eq!(runtime.remaining_fuel().is_some(), is_metered);
        }
        SystemRuntime::reset_cached_runtimes();
    }

    /// Wasmtime runs a source that the module may not be made of, or that it cannot serve, nowhere:
    /// the module itself runs then, with one result on every node.
    #[test]
    fn a_module_that_its_source_cannot_stand_in_for_runs_itself() {
        let returns = |status: i32| {
            format!(
                r#"(module (memory (export "memory") 1)
                    (func (export "main") (param i32 i32) (result i32) i32.const {status}))"#
            )
        };
        let address = PRECOMPILE_WASM_RUNTIME;
        let source = |status| wat::parse_str(returns(status)).unwrap();
        let encoded = stored(address, &returns(-7)).encode();
        let place = encoded
            .windows(source(-7).len())
            .position(|bytes| bytes == source(-7))
            .expect("the module holds its source");
        let with_source = |source: &[u8]| {
            let mut encoded = encoded.clone();
            encoded[place..][..source.len()].copy_from_slice(source);
            Arc::new(Module::decode(&encoded).unwrap())
        };
        let mut broken = source(-7);
        broken[0] = 1;
        let hides_its_memory = r#"(module (memory 1) (data (i32.const 0) "\f9\ff\ff\ff")
            (func (export "main") (param i32 i32) (result i32) (i32.load (i32.const 0))))"#;
        for module in [
            with_source(&source(-8)),
            with_source(&broken),
            stored(address, hides_its_memory),
        ] {
            SystemRuntime::reset_cached_runtimes();
            let mut runtime = runtime(address, &module, STATE_MAIN, 10_000);
            assert!(runs_on_the_interpreter(&runtime));
            assert_eq!(runtime.execute(), Ok(Outcome::Ended));
            assert_eq!(exit_code(&runtime), -7);
        }
        SystemRuntime::reset_cached_runtimes();
    }

    #[cfg(feature = "wasmtime")]
    #[test]
    fn a_module_whose_source_wasmtime_refuses_runs_itself() {
        let compile = |wasm: &[u8]| {
            compile_wasmtime_module_cached(CompilationConfig::default(), wasm, [0; 32])
        };
        let not_wasm: &[u8] = b"not Wasm";
        assert!(compile(not_wasm).is_err());
        let never_starts: &[u8] = wat::parse_str(NEVER_STARTS).unwrap().leak();
        assert!(instantiate_wasmtime(&compile(never_starts).unwrap()).is_err());
        for wasmtime_gets in [not_wasm, never_starts] {
            SystemRuntime::reset_cached_runtimes();
            WASMTIME_GETS.set(Some(wasmtime_gets));
            let mut runtime = metered_runtime(MARK_AND_SPIN, 10_000_000);
            WASMTIME_GETS.set(None);
            assert!(runs_on_the_interpreter(&runtime));
            assert_eq!(runtime.execute(), Ok(Outcome::Ended));
            assert_eq!(exit_code(&runtime), 0);
            assert_eq!(cached(runtime.key), (true, true));
        }
        SystemRuntime::reset_cached_runtimes();
    }

    /// The trouble of one machine is no result of the chain: the call goes as on a node where
    /// Wasmtime makes the instance.
    #[cfg(feature = "wasmtime")]
    #[test]
    fn an_evicted_runtime_that_wasmtime_does_not_start_again_runs_as_its_module() {
        SystemRuntime::reset_cached_runtimes();
        let compilations = SOURCE_COMPILATIONS.get();
        let mut on_wasmtime = metered_runtime(MARK_AND_SPIN, 10_000_000);
        assert!(!runs_on_the_interpreter(&on_wasmtime));
        assert_eq!(on_wasmtime.execute(), Ok(Outcome::Ended));
        assert_eq!(exit_code(&on_wasmtime), 0);
        let fuel_left = on_wasmtime.remaining_fuel();
        assert!(fuel_left.is_some());

        let mut starved = metered_runtime(MARK_AND_SPIN, 100);
        assert_eq!(starved.execute(), Err(TrapCode::OutOfFuel));
        assert_eq!(cached(starved.key), (true, false));
        let never_starts = wat::parse_str(NEVER_STARTS).unwrap();
        let config = CompilationConfig::default();
        let never_starts = compile_wasmtime_module_cached(config, &never_starts, [0; 32]).unwrap();
        RUNTIMES.with_borrow_mut(|runtimes| {
            runtimes.get_mut(&starved.key).unwrap().program = Program::Wasmtime(never_starts);
        });

        // a fresh instance, then the same one again
        for seen in [0, 7] {
            let mut runtime = metered_runtime(MARK_AND_SPIN, 10_000_000);
            assert!(runs_on_the_interpreter(&runtime));
            assert_eq!(runtime.execute(), Ok(Outcome::Ended));
            assert_eq!(exit_code(&runtime), seen);
            assert_eq!(runtime.remaining_fuel(), fuel_left);
        }
        // the module stays the program: the next eviction asks Wasmtime for nothing
        let mut starved = metered_runtime(MARK_AND_SPIN, 100);
        assert_eq!(starved.execute(), Err(TrapCode::OutOfFuel));
        assert!(RUNTIMES.with_borrow(|runtimes| {
            matches!(runtimes[&starved.key].program, Program::Module(_))
        }));
        assert_eq!(SOURCE_COMPILATIONS.get(), compilations + 1);
        SystemRuntime::reset_cached_runtimes();
    }

    /// Neither machine starts a module whose active segment does not fit, and a failure to load is
    /// not kept.
    #[test]
    fn a_module_that_does_not_start_is_not_cached() {
        SystemRuntime::reset_cached_runtimes();
        let wasm = wat::parse_str(NEVER_STARTS).unwrap();
        let compiled = compile_rwasm_maybe_system(&PRECOMPILE_EVM_RUNTIME, &wasm).unwrap();
        let result = SystemRuntime::new(
            Arc::new(compiled.module),
            B256::repeat_byte(0x39),
            PRECOMPILE_EVM_RUNTIME,
            RuntimeContext::default(),
        );
        assert_eq!(result.err(), Some(TrapCode::MemoryOutOfBounds));
        RUNTIMES.with_borrow(|runtimes| assert!(runtimes.is_empty()));
    }

    #[test]
    fn out_of_fuel_reload_instantiates_without_compiling() {
        SystemRuntime::reset_cached_runtimes();
        let compilations = SOURCE_COMPILATIONS.get();

        let mut starved = metered_runtime(MARK_AND_SPIN, 100);
        assert_eq!(starved.execute(), Err(TrapCode::OutOfFuel));
        assert_eq!(cached(starved.key), (true, false));

        // The reload gets a fresh instance: memory does not carry the marker the starved call
        // wrote.
        let mut reloaded = metered_runtime(MARK_AND_SPIN, 10_000_000);
        assert!(!Rc::ptr_eq(&starved.machine, &reloaded.machine));
        assert_eq!(reloaded.execute(), Ok(Outcome::Ended));
        assert_eq!(exit_code(&reloaded), 0);
        assert_eq!(cached(reloaded.key), (true, true));

        // A normal exit keeps the instance, so the next call still reuses it.
        let mut reused = metered_runtime(MARK_AND_SPIN, 10_000_000);
        assert!(Rc::ptr_eq(&reloaded.machine, &reused.machine));
        assert_eq!(reused.execute(), Ok(Outcome::Ended));
        assert_eq!(exit_code(&reused), 7);

        let of_one_load = u32::from(cfg!(feature = "wasmtime"));
        assert_eq!(SOURCE_COMPILATIONS.get(), compilations + of_one_load);
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn every_abnormal_exit_drops_the_instance_and_keeps_the_program() {
        let malformed = ExitCode::MalformedBuiltinParams.into_i32();
        let import = |name, ty| format!(r#"(import "fluentbase_v1preview" "{name}" {ty})"#);
        let main = |imports: String, code: &str| {
            format!(
                r#"(module {imports} (memory (export "memory") 1)
                    (func (export "main") (param i32 i32) (result i32) {code}))"#
            )
        };
        let exits = main(
            import("_exit", "(func $exit (param i32))"),
            &format!("(call $exit (i32.const {malformed})) i32.const 0"),
        );
        // the interruption of a contract: an instance that others share cannot wait for its result
        let pauses = main(
            import(
                "_exec",
                "(func $exec (param i32 i32 i32 i32 i32) (result i32))",
            ),
            "(call $exec (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0))",
        );
        let ended = Ok(Outcome::Ended);
        for (source, expected, code) in [
            (MARK_AND_SPIN, Err(TrapCode::OutOfFuel), 0),
            (&exits, ended, malformed),
            (&main(String::new(), "unreachable"), ended, FATAL),
            (&pauses, ended, FATAL),
        ] {
            SystemRuntime::reset_cached_runtimes();
            let compilations = SOURCE_COMPILATIONS.get();
            for _ in 0..3 {
                let mut runtime = metered_runtime(source, 100);
                assert_eq!(runtime.execute(), expected, "{source}");
                assert_eq!(exit_code(&runtime), code, "{source}");
                assert_eq!(cached(runtime.key), (true, false), "{source}");
            }
            let of_one_load = u32::from(cfg!(feature = "wasmtime"));
            assert_eq!(SOURCE_COMPILATIONS.get(), compilations + of_one_load);
        }
        SystemRuntime::reset_cached_runtimes();
    }
}
