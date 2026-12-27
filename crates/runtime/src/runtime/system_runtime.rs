//! System runtime with shared admission rules for rWasm and Wasmtime.
//!
//! This module implements **system runtimes** (trusted, privileged rWasm programs) executed via
//! Wasmtime. The key difference from `ContractRuntime` is that system runtimes:
//! - may be reused across multiple calls (store/instance caching),
//! - signal "soft exits" via *returned output* rather than trapping/unwinding.
//!
//! ## Fuel metering modes
//!
//! System runtimes support two fuel metering strategies:
//!
//! 1. **Self-metering** (`consume_fuel=false`): The contract manages fuel internally by calling
//!    the `_charge_fuel` syscall. Wasmtime fuel metering is disabled. This is used by runtimes
//!    like EVM_RUNTIME that have their own gas accounting.
//!
//! 2. **Engine-metered** (`consume_fuel=true`): Wasmtime automatically meters fuel for both
//!    wasm instructions and builtin syscalls. This is used by precompiles that don't self-meter:
//!    NITRO_VERIFIER, WASM_RUNTIME, WEBAUTHN_VERIFIER.
//!
//! ## Why "return output" instead of trapping?
//! Some system runtimes intentionally avoid `trap` / `halt` paths because they do not always unwind
//! the stack in the desired way for this environment. Instead, they return an output buffer where
//! the first 4 bytes are the little-endian `exit_code`, and the remaining bytes are the payload.
//!
//! ## Caching model
//! - `COMPILED_MODULES` caches compiled `wasmtime::Module` by code hash + config fingerprint.
//! - `COMPILED_RUNTIMES` caches, per thread (thread-local) and by code hash + config fingerprint,
//!   the compiled definition of a system runtime together with its instantiated
//!   `CompiledRuntime`.
//!
//! The store is reused, so the `RuntimeContext` is swapped in/out on every call.
//!
//! An abnormal exit (trap, out of fuel, non-`Ok` exit code) drops the instance, because its stack
//! and linear memory can no longer be trusted, but keeps the compiled definition. The next call
//! then only instantiates: nothing charges the caller for a reload, so a reload must not repeat
//! the compilation of the hint.

use crate::{syscall_handler::runtime_syscall_handler, RuntimeContext};
use alloc::sync::Arc;
use core::{cell::RefCell, mem::take};
use fluentbase_types::{
    Address, CompilationBackend, CompilationConfigFingerprint, CompiledModuleCacheKey, ExitCode,
    HashMap, SysFuncIdx, B256, STATE_DEPLOY, STATE_MAIN,
};
#[cfg(feature = "wasmtime")]
use rwasm::wasmtime::{compile_wasmtime_module_cached, WasmtimeExecutor, WasmtimeModule};
use rwasm::{
    CompilationConfig, ImportLinker, Opcode, RwasmModule, StateRouterConfig, StoreTr,
    StrategyDefinition, StrategyExecutor, TrapCode, Value, N_MAX_ALLOWED_MEMORY_PAGES,
};
use wasmparser::{ExternalKind, FuncType, Parser, Payload, Type, TypeRef, ValType};

/// A system runtime instance.
///
/// System runtimes are **trusted** programs executed through Wasmtime and reused across calls.
/// This wrapper owns:
/// - a cached, compiled+instantiated Wasmtime runtime (`CompiledRuntime`),
/// - the per-call `RuntimeContext` (`ctx`) which is swapped into the cached store on execution,
/// - an optional resumable interruption state used when system runtimes request an interruption.
/// - a flag indicating whether Wasmtime fuel metering is enabled (`consume_fuel`).
///
/// The runtime is keyed by `code_hash` and config fingerprint so that we only reuse compatible
/// compiled artifacts and instances.
pub struct SystemRuntime {
    /// Cached compiled runtime (Module + Store + Instance + Memory + entry functions).
    ///
    /// NOTE: This is currently not `no_std` friendly due to Wasmtime usage.
    /// The intent is to replace/relax this once rWasm ships an optimized embedded backend.
    compiled_runtime: Arc<RefCell<CompiledRuntime>>,

    /// Per-call execution context.
    ///
    /// This context is swapped into the cached store before execution and swapped back after,
    /// so that a single cached store/instance can serve multiple contract calls sequentially.
    ctx: RuntimeContext,

    /// Cache key of the system runtime program and execution policy.
    ///
    /// Used to evict this exact compiled runtime after abnormal exits.
    cache_key: CompiledModuleCacheKey,

    /// Whether Wasmtime fuel metering is enabled for this runtime.
    ///
    /// When `true`, the engine automatically charges fuel for wasm instructions and syscalls.
    /// When `false`, the contract is expected to self-meter via `_charge_fuel` syscall.
    consume_fuel: bool,
}

/// Fully initialized compiled runtime artifacts.
///
/// This structure is cached and reused. It contains:
/// - a compiled Wasmtime `Module`,
/// - a `Store<RuntimeContext>` holding runtime state and a swap-in context,
/// - an instantiated `Instance` and its exported memory,
/// - cached exported entry functions.
type CompiledRuntime = StrategyExecutor<RuntimeContext>;

/// A system runtime compiled by the backend this build executes it with, not yet instantiated.
///
/// Instantiating from it yields the same fresh instance a full load does, without compiling.
#[cfg(feature = "wasmtime")]
type CompiledDefinition = WasmtimeModule;
#[cfg(not(feature = "wasmtime"))]
type CompiledDefinition = StrategyDefinition;

/// A cache entry: the compiled definition and the instance currently serving calls, if any.
struct CachedSystemRuntime {
    /// Outlives the instance, so that replacing an evicted instance does not compile again.
    definition: CompiledDefinition,
    /// `None` after an abnormal exit evicted the instance; the next call instantiates a new one.
    instance: Option<Arc<RefCell<CompiledRuntime>>>,
}

thread_local! {
    /// Thread-local cache of compiled and instantiated runtimes keyed by code hash and config
    /// fingerprint.
    ///
    /// We keep this thread-local because Wasmtime components are not generally inexpensive to share across
    /// threads without careful synchronization, and because per-thread reuse is often enough.
    static COMPILED_RUNTIMES: RefCell<HashMap<CompiledModuleCacheKey, CachedSystemRuntime>> =
        RefCell::new(HashMap::new());
}

impl SystemRuntime {
    /// Clears the per-thread cache of compiled and instantiated runtimes.
    ///
    /// Useful in tests or when a process needs to drop cached instances (e.g. after an upgrade).
    pub fn reset_cached_runtimes() {
        COMPILED_RUNTIMES.with_borrow_mut(|compiled_runtimes| {
            compiled_runtimes.clear();
        });
    }

    /// Drops the cached instance after an abnormal exit and keeps its compiled definition.
    ///
    /// The instance is selected by cache key, exactly as before the definition was retained, so
    /// which calls run on a fresh instance is unchanged.
    fn evict_cached_runtime(&self, reason: &'static str) {
        COMPILED_RUNTIMES.with_borrow_mut(|compiled_runtimes| {
            if let Some(cached) = compiled_runtimes.get_mut(&self.cache_key) {
                cached.instance = None;
            }
        });
        crate::metrics::record_system_runtime_cache_invalidation(
            self.cache_key.config_fingerprint,
            reason,
        );
    }

    /// Creates a new `SystemRuntime`.
    ///
    /// If a compatible instance is present in the thread-local cache, it will be reused. If only
    /// its compiled definition is (the instance was evicted after an abnormal exit), a new
    /// instance is created from that definition. Otherwise, this function compiles/loads the
    /// module and instantiates it with imports wired via `import_linker`.
    /// Compilation and instantiation failures return an error without caching an instance.
    /// Loading uses only the backend selected by the `wasmtime` feature; admission
    /// ([`validate_system_runtime`]) is where the hint must pass every backend the crate links.
    ///
    /// ## Fuel metering
    ///
    /// The `consume_fuel` parameter determines whether Wasmtime fuel metering is enabled:
    /// - `true`: Engine automatically meters fuel (for NITRO, WASM_RUNTIME, WEBAUTHN)
    /// - `false`: Contract self-meters via `_charge_fuel` syscall (for EVM_RUNTIME, etc.)
    pub fn new(
        rwasm_module: RwasmModule,
        import_linker: Arc<ImportLinker>,
        code_hash: B256,
        address: Address,
        ctx: RuntimeContext,
        consume_fuel: bool,
    ) -> Result<Self, TrapCode> {
        let cache_key = CompiledModuleCacheKey::new(
            code_hash,
            system_runtime_fingerprint(address, consume_fuel),
        );
        let compiled_runtime = COMPILED_RUNTIMES.with_borrow_mut(|compiled_runtimes| {
            if let Some(cached) = compiled_runtimes.get_mut(&cache_key) {
                if let Some(compiled_runtime) = cached.instance.clone() {
                    crate::metrics::record_system_runtime_cache_lookup(
                        cache_key.config_fingerprint,
                        true,
                    );
                    return Ok(compiled_runtime);
                }
                crate::metrics::record_system_runtime_cache_lookup(
                    cache_key.config_fingerprint,
                    false,
                );
                // The instance was evicted after an abnormal exit. Its definition is still
                // valid, so replace the instance without compiling the hint again.
                let executor = instantiate_system_runtime(&cached.definition, import_linker)?;
                #[allow(clippy::arc_with_non_send_sync)]
                let compiled_runtime = Arc::new(RefCell::new(executor));
                cached.instance = Some(compiled_runtime.clone());
                return Ok(compiled_runtime);
            }
            crate::metrics::record_system_runtime_cache_lookup(cache_key.config_fingerprint, false);

            // The full config (with the import linker and the state router) is only needed to
            // compile the module, so it is built on the miss path alone.
            let config = system_runtime_compilation_config(import_linker.clone(), consume_fuel);
            let definition = compile_system_runtime(&rwasm_module.hint_section, config)?;
            let executor = instantiate_system_runtime(&definition, import_linker)?;

            #[allow(clippy::arc_with_non_send_sync)]
            let compiled_runtime = Arc::new(RefCell::new(executor));
            compiled_runtimes.insert(
                cache_key,
                CachedSystemRuntime {
                    definition,
                    instance: Some(compiled_runtime.clone()),
                },
            );
            Ok(compiled_runtime)
        })?;

        Ok(Self {
            compiled_runtime,
            ctx,
            cache_key,
            consume_fuel,
        })
    }

    /// Executes the system runtime entrypoint and updates `self.ctx.execution_result`.
    ///
    /// Execution uses the cached store/instance. Before calling into Wasmtime, we swap
    /// `self.ctx` into the store to ensure syscalls and state access refer to the correct context.
    ///
    /// ## Fuel metering
    ///
    /// If `consume_fuel=true`, the fuel limit is set in the store before execution. Wasmtime
    /// will automatically decrement fuel as instructions execute.
    ///
    /// ## Error handling model
    /// - If the engine traps unexpectedly, we **do not propagate** the trap outward as fatal.
    ///   Instead, we evict this instance, mark `UnexpectedFatalExecutionFailure` in
    ///   `execution_result` and return `Ok(())`; the REVM boundary
    ///   (`process_execution_result`) turns that code into a deterministic frame halt.
    /// - Normal completion is signaled by output where the first 4 bytes are LE `exit_code`.
    /// - Interruption is requested by returning `ExitCode::InterruptionCalled` in that header.
    pub fn execute(&mut self) -> Result<(), TrapCode> {
        let mut compiled_runtime = self.compiled_runtime.borrow_mut();

        // Rewrite runtime context before each call, since we reuse the same store/runtime instance
        // across multiple calls. We must replace whatever context was left from the previous call.
        //
        // Safety: Calls into a cached runtime must be strictly sequential. No reentrancy or
        // overlapping calls are allowed because we swap a single `RuntimeContext` in/out.
        core::mem::swap(compiled_runtime.data_mut(), &mut self.ctx);

        // If fuel metering is enabled, set the fuel limit before execution.
        // The store is reused, so we must reset fuel for each new call.
        let fuel_limit = compiled_runtime.data().fuel_limit;
        compiled_runtime.reset_fuel(fuel_limit);

        // Choose an entrypoint based on the current execution state.
        let entrypoint = match compiled_runtime.data().state {
            STATE_MAIN => "main",
            STATE_DEPLOY => "deploy",
            _ => unreachable!(),
        };

        let mut output = [Value::I32(0)];
        // Rust generates a C-style `main(argc: i32, argv: i32) -> i32` signature for wasm targets when `main` returns `i32`.
        // Even in `no_std`, the toolchain follows the traditional C/WASI ABI convention where `argc` and `argv` are passed
        // as 32-bit values (wasm pointers).
        //
        // We do not use command-line arguments in this environment, so we pass `0, 0` as dummy values.
        // The generated shim ignores them unless argument handling is explicitly implemented.
        //
        // https://reviews.llvm.org/D70700
        let result = if entrypoint == "main" {
            compiled_runtime.execute(entrypoint, &[Value::I32(0), Value::I32(0)], &mut output)
        } else {
            compiled_runtime.execute(entrypoint, &[], &mut output)
        };
        let exit_code = output[0].i32().unwrap();

        // Always swap back immediately after the call, so we keep `self.ctx` authoritative.
        core::mem::swap(compiled_runtime.data_mut(), &mut self.ctx);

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
            self.evict_cached_runtime("exit_code");
            // We return `Ok` here because the exit code is already set
            return Ok(());
        } else {
            self.ctx.execution_result.exit_code = exit_code;
        }

        // If wasmtime trapped, treat it as an unexpected fatal failure and degrade into a safe
        // error code. This avoids propagating a raw trap across the execution boundary.
        if let Err(trap_code) = result.as_ref() {
            // The trap `OutOfFuel` is expected for engine-metered precompiles when fuel is exhausted.
            if *trap_code == TrapCode::OutOfFuel {
                // This case is tricky, because if it happens, then we might have corrupted stack and
                // uncleaned memory. Since we can't handle it gracefully, then we can only reset the existing
                // runtime to make sure memory and stack are clean. The caller loses only the gas it
                // forwarded, which can be next to nothing, so the reset has to stay cheap: the
                // eviction drops the instance and keeps the compiled definition.
                self.evict_cached_runtime("out_of_fuel");
                // Forward the `OutOfFuel` trap to the outer executor, so it can handle it gracefully.
                return Err(*trap_code);
            }
            self.evict_cached_runtime("unexpected_trap");
            eprintln!(
                "runtime: unexpected trap inside system runtime: {:?} ({}) (investigate)",
                trap_code, trap_code,
            );
            self.ctx.execution_result.exit_code =
                ExitCode::UnexpectedFatalExecutionFailure.into_i32();
            return Ok(());
        }

        // If exit code indicates an interruption, convert it into a trap that the outer executor
        // understands (`TrapCode::InterruptionCalled`).
        //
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
            return Err(TrapCode::InterruptionCalled);
        }

        result
    }

    /// Resumes execution after an interruption.
    ///
    /// System runtimes do not support "native" resumable interruptions internally in the same way
    /// as contract runtimes. Therefore, resume currently re-enters `execute()` after clearing any
    /// stale output.
    ///
    /// Note: `exit_code` and `fuel_consumed` are intentionally ignored here because fuel metering
    /// is handled by `RuntimeContext`, and exit codes are encoded in returned output.
    pub fn resume(&mut self, _exit_code: i32, _fuel_consumed: u64) -> Result<(), TrapCode> {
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
        let mut compiled_runtime = self.compiled_runtime.borrow_mut();
        compiled_runtime.memory_write(offset, data)
    }

    /// Reads bytes from the system runtime's linear memory.
    ///
    /// Bounds violations are mapped into `TrapCode::MemoryOutOfBounds`.
    pub fn memory_read(&mut self, offset: usize, buffer: &mut [u8]) -> Result<(), TrapCode> {
        let mut compiled_runtime = self.compiled_runtime.borrow_mut();
        compiled_runtime.memory_read(offset, buffer)
    }

    /// Returns remaining fuel if fuel metering is enabled.
    ///
    /// For engine-metered precompiles (`consume_fuel=true`), returns the actual remaining fuel
    /// from the Wasmtime store.
    ///
    /// For self-metering runtimes (`consume_fuel=false`), returns `None` because fuel is
    /// tracked in `RuntimeContext` via `_charge_fuel` syscall, not in the Wasmtime store.
    pub fn remaining_fuel(&self) -> Option<u64> {
        let compiled_runtime = self.compiled_runtime.borrow();
        if self.consume_fuel {
            compiled_runtime.remaining_fuel()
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

/// Checks system-runtime admission with the rules shared by both node flavours.
///
/// Admission compiles and instantiates the hint with rWasm, the canonical validator on either
/// flavour, and enforces the executor's entrypoint ABI straight from the Wasm export section, so
/// that rule does not depend on which backend the crate links. With the `wasmtime` feature it
/// also compiles and instantiates the hint with Wasmtime, the backend that flavour executes it
/// with. It only initializes modules; it never invokes a runtime entrypoint, and the rWasm
/// compiler rejects start sections before either backend can instantiate the module.
///
/// The default executor is built with the same `import_linker_v1_preview`; keep them in sync.
pub fn validate_system_runtime(wasm: &[u8], address: Address) -> Result<(), TrapCode> {
    let import_linker = fluentbase_types::import_linker_v1_preview();
    let config = system_runtime_compilation_config(
        import_linker.clone(),
        fluentbase_types::is_engine_metered_precompile(&address),
    );
    let definition = compile_rwasm(config.clone(), wasm)?;
    instantiate_rwasm(&definition, import_linker.clone())?;
    // The rWasm state router permits arbitrary entrypoint types for trusted runtimes.
    // SystemRuntime::execute calls `main(argc, argv) -> i32` and `deploy() -> i32` and reads an
    // i32 status, so enforce that ABI before a backend can return a differently typed value.
    // `deploy` is optional: runtimes that never run in the deploy state do not export it. It may
    // also be the legacy SDK shape `deploy() -> ()`, which older upgrades already installed; the
    // executor fails such a call cleanly and identically on both backends, whereas a non-i32
    // result would be read as the i32 status.
    require_entrypoint_abi(wasm, "main", 2, true, false)?;
    require_entrypoint_abi(wasm, "deploy", 0, false, true)?;
    #[cfg(feature = "wasmtime")]
    {
        let module = compile_wasmtime(config, wasm)?;
        instantiate_wasmtime(&module, import_linker)?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Number of hint compilations on this thread, so tests can tell a reload that only
    /// instantiates from one that compiles.
    static HINT_COMPILATIONS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Compiles an admitted hint with Wasmtime, the backend this build executes system runtimes with.
///
/// The rWasm compiler always runs first as the canonical validator, so no start function can
/// execute while loading on either flavour.
#[cfg(feature = "wasmtime")]
fn compile_system_runtime(
    wasm: &[u8],
    config: CompilationConfig,
) -> Result<CompiledDefinition, TrapCode> {
    #[cfg(test)]
    HINT_COMPILATIONS.set(HINT_COMPILATIONS.get() + 1);
    compile_rwasm(config.clone(), wasm)?;
    compile_wasmtime(config, wasm)
}

/// Compiles an admitted hint with rWasm, the only backend this build links.
#[cfg(not(feature = "wasmtime"))]
fn compile_system_runtime(
    wasm: &[u8],
    config: CompilationConfig,
) -> Result<CompiledDefinition, TrapCode> {
    #[cfg(test)]
    HINT_COMPILATIONS.set(HINT_COMPILATIONS.get() + 1);
    compile_rwasm(config, wasm)
}

/// Creates a fresh instance of a compiled system runtime.
#[cfg(feature = "wasmtime")]
fn instantiate_system_runtime(
    definition: &CompiledDefinition,
    import_linker: Arc<ImportLinker>,
) -> Result<CompiledRuntime, TrapCode> {
    let executor = instantiate_wasmtime(definition, import_linker)?;
    Ok(StrategyExecutor::Wasmtime { executor })
}

/// Creates a fresh instance of a compiled system runtime.
#[cfg(not(feature = "wasmtime"))]
fn instantiate_system_runtime(
    definition: &CompiledDefinition,
    import_linker: Arc<ImportLinker>,
) -> Result<CompiledRuntime, TrapCode> {
    instantiate_rwasm(definition, import_linker)
}

/// Compiles the hint with the rWasm validator. In particular this rejects start functions,
/// unsupported imports and memory limits.
fn compile_rwasm(config: CompilationConfig, wasm: &[u8]) -> Result<StrategyDefinition, TrapCode> {
    StrategyDefinition::new_as_rwasm(config, wasm).map_err(|_| TrapCode::IllegalOpcode)
}

fn instantiate_rwasm(
    definition: &StrategyDefinition,
    import_linker: Arc<ImportLinker>,
) -> Result<CompiledRuntime, TrapCode> {
    #[cfg(not(feature = "lasting-runtimes"))]
    let create = StrategyDefinition::create_executor;
    #[cfg(feature = "lasting-runtimes")]
    let create = StrategyDefinition::create_lasting_executor;
    create(
        definition,
        import_linker,
        RuntimeContext::default(),
        runtime_syscall_handler,
        None,
        Some(N_MAX_ALLOWED_MEMORY_PAGES),
    )
    .map_err(|_| TrapCode::IllegalOpcode)
}

/// Compiles the hint with Wasmtime through rWasm's process-wide module cache. The cache key
/// covers the compilation config and the Wasm bytes, so admission pre-warms execution.
#[cfg(feature = "wasmtime")]
fn compile_wasmtime(config: CompilationConfig, wasm: &[u8]) -> Result<WasmtimeModule, TrapCode> {
    let mut cache_identity = CompilationConfigFingerprint::from_config(
        &config,
        CompilationBackend::Wasmtime,
        Address::ZERO,
    )
    .stable_bytes();
    cache_identity.extend_from_slice(fluentbase_types::keccak256(wasm).as_slice());
    compile_wasmtime_module_cached(config, wasm, fluentbase_types::keccak256(cache_identity).0)
        .map_err(|_| TrapCode::IllegalOpcode)
}

/// Instantiates a compiled Wasmtime module through fallible APIs.
///
/// A module that links or instantiates badly is reported as an error, never a panic: admission
/// runs this on untrusted upgrade payloads, and the store limits derive from
/// `N_MAX_ALLOWED_MEMORY_PAGES` rather than from the module contents.
#[cfg(feature = "wasmtime")]
fn instantiate_wasmtime(
    module: &WasmtimeModule,
    import_linker: Arc<ImportLinker>,
) -> Result<WasmtimeExecutor<RuntimeContext>, TrapCode> {
    WasmtimeExecutor::try_new(
        module.clone(),
        import_linker,
        RuntimeContext::default(),
        runtime_syscall_handler,
        None,
        Some(N_MAX_ALLOWED_MEMORY_PAGES),
    )
    .map_err(|_| TrapCode::IllegalOpcode)
}

/// Requires an exported entrypoint to be a function taking `params` i32 arguments and returning
/// one i32, or nothing when `allow_unit_result`. A missing export is an error only when
/// `required`.
fn require_entrypoint_abi(
    wasm: &[u8],
    name: &str,
    params: usize,
    required: bool,
    allow_unit_result: bool,
) -> Result<(), TrapCode> {
    let func_type = match exported_entrypoint(wasm, name)? {
        ExportedEntrypoint::Missing if !required => return Ok(()),
        ExportedEntrypoint::Missing | ExportedEntrypoint::NotAFunction => {
            return Err(TrapCode::IllegalOpcode)
        }
        ExportedEntrypoint::Function(func_type) => func_type,
    };
    let params_match = func_type.params().len() == params
        && func_type.params().iter().all(|ty| *ty == ValType::I32);
    let result_matches = match func_type.results() {
        [] => allow_unit_result,
        [ValType::I32] => true,
        _ => false,
    };
    (params_match && result_matches)
        .then_some(())
        .ok_or(TrapCode::IllegalOpcode)
}

/// What a module exports under an entrypoint name.
enum ExportedEntrypoint {
    Missing,
    NotAFunction,
    Function(FuncType),
}

/// Resolves the export `name` of a Wasm binary the rWasm compiler has already validated.
///
/// Reading the export section directly keeps the entrypoint rule independent of the backend a
/// build links. The function index space starts with the imported functions, so an export index
/// below the import count names an import's type and the rest index the function section.
fn exported_entrypoint(wasm: &[u8], name: &str) -> Result<ExportedEntrypoint, TrapCode> {
    fn malformed(_: wasmparser::BinaryReaderError) -> TrapCode {
        TrapCode::IllegalOpcode
    }
    let mut func_types = Vec::new();
    let mut func_type_indices = Vec::new();
    let mut export = None;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload.map_err(malformed)? {
            Payload::TypeSection(section) => {
                for ty in section {
                    let Type::Func(func_type) = ty.map_err(malformed)?;
                    func_types.push(func_type);
                }
            }
            Payload::ImportSection(section) => {
                for import in section {
                    if let TypeRef::Func(type_index) = import.map_err(malformed)?.ty {
                        func_type_indices.push(type_index);
                    }
                }
            }
            Payload::FunctionSection(section) => {
                for type_index in section {
                    func_type_indices.push(type_index.map_err(malformed)?);
                }
            }
            Payload::ExportSection(section) => {
                for entry in section {
                    let entry = entry.map_err(malformed)?;
                    if entry.name == name {
                        export = Some((entry.kind, entry.index));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(match export {
        None => ExportedEntrypoint::Missing,
        Some((ExternalKind::Func, index)) => func_type_indices
            .get(index as usize)
            .and_then(|type_index| func_types.get(*type_index as usize))
            .map(|func_type| ExportedEntrypoint::Function(func_type.clone()))
            .ok_or(TrapCode::IllegalOpcode)?,
        Some(_) => ExportedEntrypoint::NotAFunction,
    })
}

/// Compilation policy flags shared by every system runtime.
///
/// This is the part of the config the cache fingerprint is derived from; it carries no import
/// linker and no state router, so computing a cache key stays allocation-free on the per-frame
/// path. [`system_runtime_compilation_config`] adds the remaining pieces for actual loading.
fn system_runtime_policy(consume_fuel: bool) -> CompilationConfig {
    CompilationConfig::default()
        .with_allow_malformed_entrypoint_func_type(true)
        .with_consume_fuel(consume_fuel)
        // Wasmtime meters bulk operations itself; rWasm instrumentation would diverge.
        .with_consume_fuel_for_bulk_ops(false)
        .with_consume_fuel_for_params_and_locals(false)
        .with_builtins_consume_fuel(false)
        .with_max_allowed_memory_pages(N_MAX_ALLOWED_MEMORY_PAGES)
}

/// Cache-key fingerprint for the system runtime at `address` under the active backend.
fn system_runtime_fingerprint(
    address: Address,
    consume_fuel: bool,
) -> CompilationConfigFingerprint {
    CompilationConfigFingerprint::from_config(
        &system_runtime_policy(consume_fuel),
        if cfg!(feature = "wasmtime") {
            CompilationBackend::Wasmtime
        } else {
            CompilationBackend::Rwasm
        },
        address,
    )
}

fn system_runtime_compilation_config(
    import_linker: Arc<ImportLinker>,
    consume_fuel: bool,
) -> CompilationConfig {
    system_runtime_policy(consume_fuel)
        .with_state_router(StateRouterConfig {
            states: Box::new([("deploy".into(), STATE_DEPLOY), ("main".into(), STATE_MAIN)]),
            opcode: Some(Opcode::Call(SysFuncIdx::STATE as u32)),
        })
        .with_import_linker(import_linker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluentbase_types::{import_linker_v1_preview, ExitCode};
    use rwasm::{InstructionSet, RwasmModuleInner};

    fn system_module(wat_source: &str) -> RwasmModule {
        RwasmModuleInner {
            code_section: InstructionSet::default(),
            hint_section: wat::parse_str(wat_source).expect("test WAT must compile"),
            data_section: vec![],
            elem_section: vec![],
            source_pc: 0,
            ..Default::default()
        }
        .into()
    }

    fn test_code_hash() -> B256 {
        B256::from([0x39; 32])
    }

    /// Whether an instance is cached under `cache_key`.
    fn cache_contains(cache_key: CompiledModuleCacheKey) -> bool {
        COMPILED_RUNTIMES.with_borrow(|compiled_runtimes| {
            compiled_runtimes
                .get(&cache_key)
                .is_some_and(|cached| cached.instance.is_some())
        })
    }

    /// Whether a compiled definition is cached under `cache_key`, with or without an instance.
    fn definition_cached(cache_key: CompiledModuleCacheKey) -> bool {
        COMPILED_RUNTIMES
            .with_borrow(|compiled_runtimes| compiled_runtimes.contains_key(&cache_key))
    }

    fn hint_compilations() -> usize {
        HINT_COMPILATIONS.get()
    }

    /// Loads `wat_source` as an engine-metered system runtime under the shared test code hash.
    fn metered_runtime(wat_source: &str, fuel_limit: u64) -> SystemRuntime {
        SystemRuntime::new(
            system_module(wat_source),
            import_linker_v1_preview(),
            test_code_hash(),
            Address::ZERO,
            RuntimeContext::default().with_fuel_limit(fuel_limit),
            true,
        )
        .expect("test system runtime must load")
    }

    /// Returns what the first word of memory held on entry, marks it, then burns fuel in a loop.
    /// A fresh instance therefore returns 0 and a reused one returns the marker.
    const MARK_AND_SPIN: &str = r#"
        (module
          (memory (export "memory") 1)
          (func (export "main") (param i32 i32) (result i32)
            (local $i i32) (local $seen i32)
            (local.set $seen (i32.load (i32.const 0)))
            (i32.store (i32.const 0) (i32.const 7))
            (loop $spin
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br_if $spin (i32.lt_u (local.get $i) (i32.const 10000))))
            (local.get $seen)))
    "#;

    #[test]
    fn system_runtime_config_disables_rwasm_bulk_op_metering() {
        let config = system_runtime_compilation_config(import_linker_v1_preview(), true);

        assert!(config.consume_fuel);
        assert!(!config.consume_fuel_for_bulk_ops);
    }

    #[test]
    fn system_runtime_fingerprint_matches_the_full_compilation_config() {
        for (address, consume_fuel) in [
            (fluentbase_types::PRECOMPILE_EVM_RUNTIME, false),
            (fluentbase_types::PRECOMPILE_WASM_RUNTIME, true),
        ] {
            let config =
                system_runtime_compilation_config(import_linker_v1_preview(), consume_fuel);
            let backend = if cfg!(feature = "wasmtime") {
                CompilationBackend::Wasmtime
            } else {
                CompilationBackend::Rwasm
            };
            assert_eq!(
                system_runtime_fingerprint(address, consume_fuel),
                CompilationConfigFingerprint::from_config(&config, backend, address),
                "{address} consume_fuel={consume_fuel}"
            );
        }
    }

    #[test]
    fn system_runtime_admission_rejects_invalid_modules() {
        let invalid_modules = [
            // Rejected by rWasm before Wasmtime can run a trapping start function.
            r#"(module (func $start unreachable) (start $start)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            // Wasm validates, but its active data segment cannot be instantiated.
            r#"(module (memory (export "memory") 1)
                (data (i32.const 65536) "x")
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            // An active element segment extends beyond the initial table.
            r#"(module (table 1 funcref) (func $f) (elem (i32.const 1) $f)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (import "unknown" "function" (func))
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (memory 65536)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (func (export "main") (param i32 i32) (result i64) i64.const 0))"#,
            r#"(module (func (export "main") (result i32) i32.const 0))"#,
            // `deploy` is optional, but every EVM CREATE runs the owner runtime in the deploy
            // state and reads an i32 status from it, so an exported `deploy` must return an i32
            // or, in the legacy SDK shape, nothing at all.
            r#"(module (func (export "deploy") (result i64) i64.const 0)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (func (export "deploy") (param i32) (result i32) i32.const 0)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (global (export "deploy") i32 (i32.const 0))
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        ];
        for address in [
            fluentbase_types::PRECOMPILE_EVM_RUNTIME,
            fluentbase_types::PRECOMPILE_WASM_RUNTIME,
        ] {
            assert_eq!(
                validate_system_runtime(b"invalid wasm", address),
                Err(TrapCode::IllegalOpcode)
            );
            for source in invalid_modules {
                let wasm = wat::parse_str(source).unwrap();
                assert_eq!(
                    validate_system_runtime(&wasm, address),
                    Err(TrapCode::IllegalOpcode),
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn system_runtime_deploy_entrypoint_is_optional_and_executes() {
        for source in [
            r#"(module (memory (export "memory") 1)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            r#"(module (memory (export "memory") 1)
                (func (export "deploy") (result i32) i32.const 0)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            // Legacy SDK shape, already installed by earlier upgrades on live networks.
            r#"(module (memory (export "memory") 1)
                (func (export "deploy"))
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        ] {
            let wasm = wat::parse_str(source).unwrap();
            assert_eq!(
                validate_system_runtime(&wasm, Address::ZERO),
                Ok(()),
                "{source}"
            );
        }
        SystemRuntime::reset_cached_runtimes();
        let module = system_module(
            r#"(module (memory (export "memory") 1)
            (func (export "deploy") (result i32) i32.const 0)
            (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        );
        let mut runtime = SystemRuntime::new(
            module,
            import_linker_v1_preview(),
            test_code_hash(),
            Address::ZERO,
            RuntimeContext::default()
                .with_fuel_limit(10_000)
                .with_state(STATE_DEPLOY),
            false,
        )
        .unwrap();
        runtime.execute().unwrap();
        assert_eq!(
            runtime.context().execution_result.exit_code,
            ExitCode::Ok.into_i32()
        );
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn system_runtime_entrypoint_abi_resolves_types_through_imports() {
        // Imported functions come first in the function index space, and every real system
        // runtime imports syscalls. The type indices are also shuffled so that a resolver
        // confusing function indices with type indices would misread `main` as `() -> ()`.
        let accepted = wat::parse_str(
            r#"(module
            (type $unit (func))
            (type $exit (func (param i32)))
            (type $main (func (param i32 i32) (result i32)))
            (import "fluentbase_v1preview" "_exit" (func $_exit (type $exit)))
            (import "fluentbase_v1preview" "_write" (func $_write (param i32 i32)))
            (memory (export "memory") 1)
            (func (export "deploy") (type $unit))
            (func (export "main") (type $main) i32.const 0))"#,
        )
        .unwrap();
        assert_eq!(validate_system_runtime(&accepted, Address::ZERO), Ok(()));
        assert!(matches!(
            exported_entrypoint(&accepted, "main"),
            Ok(ExportedEntrypoint::Function(func_type))
                if func_type.params() == [ValType::I32, ValType::I32]
                    && func_type.results() == [ValType::I32]
        ));
        assert!(matches!(
            exported_entrypoint(&accepted, "memory"),
            Ok(ExportedEntrypoint::NotAFunction)
        ));
        assert!(matches!(
            exported_entrypoint(&accepted, "_exit"),
            Ok(ExportedEntrypoint::Missing)
        ));
        // Re-exporting an import resolves to the import's type, not to the type of the first
        // function defined by the module.
        let rejected = wat::parse_str(
            r#"(module
            (import "fluentbase_v1preview" "_exit" (func $_exit (param i32)))
            (memory (export "memory") 1)
            (func $deploy_shape (result i32) i32.const 0)
            (export "deploy" (func $_exit))
            (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        )
        .unwrap();
        assert_eq!(
            validate_system_runtime(&rejected, Address::ZERO),
            Err(TrapCode::IllegalOpcode)
        );
    }

    #[test]
    fn system_runtime_admission_preserves_backend_and_execution() {
        for address in [
            fluentbase_types::PRECOMPILE_EVM_RUNTIME,
            fluentbase_types::PRECOMPILE_WASM_RUNTIME,
        ] {
            SystemRuntime::reset_cached_runtimes();
            let module = system_module(
                r#"(module
                (memory (export "memory") 1)
                (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
            );
            assert_eq!(
                validate_system_runtime(&module.hint_section, address),
                Ok(())
            );
            let mut runtime = SystemRuntime::new(
                module,
                import_linker_v1_preview(),
                test_code_hash(),
                address,
                RuntimeContext::default().with_fuel_limit(10_000),
                fluentbase_types::is_engine_metered_precompile(&address),
            )
            .unwrap();
            #[cfg(feature = "wasmtime")]
            assert!(matches!(
                *runtime.compiled_runtime.borrow(),
                StrategyExecutor::Wasmtime { .. }
            ));
            #[cfg(not(feature = "wasmtime"))]
            assert!(matches!(
                *runtime.compiled_runtime.borrow(),
                StrategyExecutor::Rwasm { .. }
            ));
            runtime.execute().unwrap();
            assert_eq!(
                runtime.context().execution_result.exit_code,
                ExitCode::Ok.into_i32()
            );
            assert!(cache_contains(runtime.cache_key));
        }
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn system_runtime_rejected_initialization_does_not_poison_cache() {
        SystemRuntime::reset_cached_runtimes();
        let module = system_module(
            r#"(module (func $start unreachable) (start $start)
            (func (export "main") (param i32 i32) (result i32) i32.const 0))"#,
        );
        let result = SystemRuntime::new(
            module,
            import_linker_v1_preview(),
            test_code_hash(),
            Address::ZERO,
            RuntimeContext::default(),
            false,
        );
        assert!(matches!(result, Err(TrapCode::IllegalOpcode)));
        COMPILED_RUNTIMES.with_borrow(|cache| assert!(cache.is_empty()));
    }

    #[test]
    fn unexpected_trap_evicts_cached_runtime() {
        SystemRuntime::reset_cached_runtimes();

        let code_hash = test_code_hash();
        let trapping_module = system_module(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "main") (param i32 i32) (result i32)
                i32.const 0
                i32.const 7
                i32.store
                unreachable
                i32.const 0))
            "#,
        );

        let mut runtime = SystemRuntime::new(
            trapping_module,
            import_linker_v1_preview(),
            code_hash,
            Address::ZERO,
            RuntimeContext::default().with_fuel_limit(10_000),
            false,
        )
        .unwrap();
        let cache_key = runtime.cache_key;

        runtime
            .execute()
            .expect("unexpected traps are mapped to exit codes");

        assert_eq!(
            runtime.context().execution_result.exit_code,
            ExitCode::UnexpectedFatalExecutionFailure.into_i32()
        );
        assert!(!cache_contains(cache_key));
        // Only the instance is dropped: the definition stays for the next call to instantiate.
        assert!(definition_cached(cache_key));

        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn out_of_fuel_reload_instantiates_without_compiling() {
        SystemRuntime::reset_cached_runtimes();
        let compilations = hint_compilations();

        let mut starved = metered_runtime(MARK_AND_SPIN, 100);
        let cache_key = starved.cache_key;
        assert_eq!(starved.execute(), Err(TrapCode::OutOfFuel));
        assert!(!cache_contains(cache_key));
        assert!(definition_cached(cache_key));

        // The reload gets a fresh instance (memory does not carry the marker the starved call
        // wrote) and does not compile the hint again.
        let mut reloaded = metered_runtime(MARK_AND_SPIN, 10_000_000);
        assert!(!Arc::ptr_eq(
            &starved.compiled_runtime,
            &reloaded.compiled_runtime
        ));
        assert_eq!(reloaded.execute(), Ok(()));
        assert_eq!(reloaded.context().execution_result.exit_code, 0);
        assert!(cache_contains(cache_key));

        // A normal exit keeps the instance, so the next call still reuses it.
        let mut reused = metered_runtime(MARK_AND_SPIN, 10_000_000);
        assert!(Arc::ptr_eq(
            &reloaded.compiled_runtime,
            &reused.compiled_runtime
        ));
        assert_eq!(reused.execute(), Ok(()));
        assert_eq!(reused.context().execution_result.exit_code, 7);

        assert_eq!(hint_compilations(), compilations + 1);
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn repeated_abnormal_exits_compile_the_hint_once() {
        let exit_code = ExitCode::MalformedBuiltinParams.into_i32();
        let exits_with_code = format!(
            r#"(module
              (import "fluentbase_v1preview" "_exit" (func $_exit (param i32)))
              (memory (export "memory") 1)
              (func (export "main") (param i32 i32) (result i32)
                (call $_exit (i32.const {exit_code}))
                i32.const 0))"#
        );
        let traps = r#"(module
          (memory (export "memory") 1)
          (func (export "main") (param i32 i32) (result i32) unreachable))"#;
        // One module per eviction reason: out of fuel, a non-`Ok` exit code, an unexpected trap.
        for (source, expected_result, expected_exit_code) in [
            (MARK_AND_SPIN, Err(TrapCode::OutOfFuel), None),
            (exits_with_code.as_str(), Ok(()), Some(exit_code)),
            (
                traps,
                Ok(()),
                Some(ExitCode::UnexpectedFatalExecutionFailure.into_i32()),
            ),
        ] {
            SystemRuntime::reset_cached_runtimes();
            let compilations = hint_compilations();
            for _ in 0..8 {
                let mut runtime = metered_runtime(source, 100);
                assert_eq!(runtime.execute(), expected_result, "{source}");
                if let Some(expected_exit_code) = expected_exit_code {
                    assert_eq!(
                        runtime.context().execution_result.exit_code,
                        expected_exit_code,
                        "{source}"
                    );
                }
                assert!(!cache_contains(runtime.cache_key), "{source}");
            }
            assert_eq!(hint_compilations(), compilations + 1, "{source}");
        }
        SystemRuntime::reset_cached_runtimes();
    }

    #[test]
    fn reset_drops_compiled_definitions() {
        SystemRuntime::reset_cached_runtimes();
        let compilations = hint_compilations();

        let runtime = metered_runtime(MARK_AND_SPIN, 100);
        assert!(definition_cached(runtime.cache_key));
        SystemRuntime::reset_cached_runtimes();
        assert!(!definition_cached(runtime.cache_key));

        metered_runtime(MARK_AND_SPIN, 100);
        assert_eq!(hint_compilations(), compilations + 2);
        SystemRuntime::reset_cached_runtimes();
    }
}
