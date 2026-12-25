# fluentbase-runtime

> NOTE: syscall extensions `bls12381`, `bn254`, `secp256k1`, and `secp256r1` are planned for
> consolidation with the weierstrass implementation.

A minimal execution environment for running rWASM smart contracts in Fluentbase. It wires the rWASM engine with
Fluentbase host syscalls, provides deterministic fuel (gas) accounting, supports resumable execution, and caches
compiled modules.

What this crate is (in short):

- Host surface for contracts compiled to rWASM (syscall dispatch, crypto/hashing, IO).
- A small executor API to run or resume contracts with precise fuel control.
- A module factory with per-code-hash caches (and optional Wasmtime artifacts) to reduce cold-start costs.

Core concepts

- RuntimeContext: Per-invocation state (fuel_limit, state selector, call_depth, input, output/return buffers). It can
  run with fuel metering disabled for proof or special flows.
- RuntimeExecutor: Trait providing execute and resume. default_runtime_executor() returns the default executor used by
  the project.
- ExecutionMode: Internal enum for concrete engines. Strategy and Rwasm are available; Wasmtime is available behind the
  wasmtime feature.
- Syscall handler: Central dispatcher mapping SysFuncIdx to handlers for IO, hashing, curves, bigint, and control (exit,
  exec, resume, fuel).
- ModuleFactory: Global, lazy-initialized cache of rWASM modules keyed by code hash. Provides warmup hooks.

Execution flow

1) Prepare a RuntimeContext with the desired fuel limit, state (entry selector), and input bytes.
2) Call RuntimeExecutor::execute with BytecodeOrHash (either the module and its code hash, or a code hash when already
   cached).
3) You receive an ExecutionResult (completed) or an interruption encoded as a positive exit_code that acts as a call_id
   to resume later.
4) To continue after an interruption (e.g., delegated call), call RuntimeExecutor::resume with the call_id, return_data,
   and fuel bookkeeping.

Fuel model

- Fuel corresponds to deterministic metering used by rWASM. RuntimeContext.fuel_limit bounds execution. disable_fuel
  lets builtins manage fuel manually.
- Syscalls include CHARGE_FUEL, plus FUEL to query remaining fuel.
- ExecutionResult exposes fuel_consumed and fuel_refunded (in fuel units). Gas conversion is the caller’s
  responsibility.

Host interface (syscalls)
Grouped by SysFuncIdx categories exposed to rWASM modules:

- Control/IO: EXIT, STATE, READ_INPUT, INPUT_SIZE, WRITE_OUTPUT, OUTPUT_SIZE, READ_OUTPUT, EXEC, RESUME, FORWARD_OUTPUT,
  DEBUG_LOG
- Fuel: CHARGE_FUEL, FUEL
- Preimage: PREIMAGE_SIZE, PREIMAGE_COPY
- Hashing: KECCAK256, KECCAK256_PERMUTE, SHA256, SHA256_EXTEND, SHA256_COMPRESS, BLAKE3, POSEIDON
- Curves/crypto: ed25519 (add, sub, mul, msm, decompress), ristretto255, secp256k1 (recover, add, double, decompress),
  secp256r1 (verify)
- Pairing-friendly: bls12-381 (G1/G2 ops, MSM, pairing, map), bn254 (G1/G2 ops, fp/fp2 ops, pairing)
- Big integer: BIGINT_MOD_EXP, BIGINT_UINT256_MUL

Resumable execution

- When a contract yields (e.g., via EXEC/RESUME patterns), the runtime returns an interruption. The
  RuntimeFactoryExecutor stores the suspended engine under a per-transaction call_id.
- The positive exit_code returned to the caller is that call_id. Use it with RuntimeExecutor::resume to continue
  execution, supplying any return_data and fuel adjustments.
- RuntimeExecutor::reset_call_id_counter clears suspended runtimes at the start of a new transaction.

Module caching and warmup

- ModuleFactory::get_module_or_init caches rWASM modules by code hash: supplied bytecode is inserted on first use, and
  a hash-only lookup resolves only while that module is resident. RuntimeExecutor::warmup pre-populates the cache.
- System runtimes are compiled once per thread and reused across calls (SystemRuntime::COMPILED_RUNTIMES), keyed by
  code hash and compilation-config fingerprint. An abnormal exit drops the cached instance and keeps its compiled
  definition, so the next call instantiates without compiling; SystemRuntime::reset_cached_runtimes drops both.

Feature flags

- std (default): Enables std dependencies in this crate and transitively in rwasm and fluentbase-types.
- wasmtime: Enables an alternative engine for debugging/profiling, plus compiled-artifact caching.
- inter-process-lock: Enables an fs2-based lock used by certain wasmtime paths.
- global-executor: Enables optional global executor helpers (not fully tested).
- debug-print, rwasm: Internal toggles.

Notes

- This crate intentionally does not define storage/account models; it focuses on execution, fuel, and host syscalls.
  Integrators plug their own state layers above this runtime.
- For debugging and developer ergonomics, enable the wasmtime feature; for proofs/no_std environments, disable default
  features and build accordingly.

Part of the Fluentbase project: https://github.com/fluentlabs-xyz/fluentbase

Root-owned execution sessions

The additive `session::RootExecutionSession` API lets an STF resolve admitted code by
hash and own non-cloneable interruption capabilities. It keeps runtime stores separate
from the default executor and exposes nested returns before parent resumption, allowing
the STF to settle journal checkpoints. Existing executor and import behavior remains
compatible. See [root execution sessions](../../docs/11-root-execution-sessions.md) and
`cargo run -p fluentbase-revm --example root_session` for a shared-state A -> B -> C example.

## Verified code

`VerifiedCode::new(raw, expected_hash)` checks the exact raw Keccak identity, whatever the length;
`from_raw` computes that identity when building a witness catalogue. Handles retain immutable raw
bytes and decode them once, within a bound, when `module` is first asked for. They do not establish
that the bytes decode, nor Wasm admission, nor grant system runtime/address privileges. Existing chain admission and journal routing remain required.

`RuntimeExecutor::execute_verified` and `warmup_verified` have default implementations forwarding
to the existing API. Executors can override them to avoid re-serializing or authenticating code.
`with_verified_codes` installs a catalogue for one root execution and restores nested scopes on
return or unwind. Legacy thread-local calls reuse its handles. `verified_code_for_raw` reuses a
hash only for the identical immutable allocation owned by the active catalogue; other bytes must
be hashed normally. Allocation addresses are cache keys only and never enter consensus state.

While the scope runs, `add_verified_code` and `forget_verified_code` let its owner hold codes for a
part of the run only. `remember_code` keeps the length and the kind of a code that was hashed in the
run also after the code is forgotten, and `known_code` gives them to whoever needs no more than that.
