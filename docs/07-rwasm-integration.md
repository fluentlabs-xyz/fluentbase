# rWasm Integration (Fluentbase View)

This document explains what Fluentbase expects from rWasm and how the boundary is wired.
It is not a replacement for upstream rWasm architecture docs.

## Integration contract in one sentence

Fluentbase uses rWasm as execution engine, but defines its own syscall ABI, state routing, fuel policy, and interruption protocol on top.

---

## Import ABI boundary

Fluentbase publishes one import namespace (`fluentbase_v1preview`) containing runtime syscalls.
Each import is mapped to:

- a syscall index,
- a fuel procedure,
- strict parameter/result shape.

This import table is part of protocol behavior. Changing it is not a local refactor.

---

## Compilation contract

Fluentbase compilation config defines:

- deploy/main state routing,
- state selector opcode wiring,
- entrypoint strictness,
- memory-page limits,
- whether engine fuel metering is enabled.

System runtimes and user contracts intentionally compile with different constraints.

Syscall fuel procedures (`crates/types/src/block_fuel.rs`) address the metered length parameter by
its position among the import's parameters. rWasm 0.4.x and the published 0.5.0 crate read that
position as a raw 32-bit stack depth; rWasm 0.6.0 counts it from the last parameter (`1` is the
last one), rejects out-of-range positions at compile time (`InvalidSyscallFuelParam`) and meters
only `i32` parameters. Every metered Fluentbase syscall takes only `i32` parameters, so both rules
resolve to the same slot and the table is valid under either.

rWasm 0.6.0 also rejects at compile time what the VM could never run or previously diverged on:
a function whose frame needs more than `N_MAX_STACK_SIZE` (8192) value-stack slots
(`StackHeightExceeded`), a table declared above `N_MAX_TABLE_SIZE` (1024) entries
(`TableSizeExceedsLimit`, previously an empty table on rWasm and a full one on Wasmtime) and a
module whose compiled code exceeds `max_code_len` (`N_DEFAULT_MAX_CODE_LEN`, 2 Mi instructions;
`CodeSizeExceeded`). These are admission changes for Wasm deployments and runtime upgrades, so a
bump that introduces them is verified by replaying every historical runtime-upgrade payload through
`validate_system_runtime` and by re-executing network history. Contract modules are routed by state
(`deploy`/`main`), so Fluentbase wraps a precompiled `RwasmModule` in
`StrategyDefinition::Rwasm { entrypoint_name: None, .. }`, which accepts whichever entrypoint name
`ContractRuntime` resolves; a module compiled with `CompilationConfig::entrypoint_name` would reject
any other name with `UnknownExternalFunction` on both backends.

rWasm 0.7.2 (0.7.1 plus a Wasmtime fix for the stack counters a tail call
made after a plain call reads) adds `entrypoint_type` to `StrategyDefinition::Rwasm`, the Wasm
signature a named entrypoint is checked against before it runs; state-routed contracts pass `None`,
so nothing changes for them. Two execution rules moved for existing bytecode: the interpreter's
value-stack window is `N_MAX_STACK_SIZE` plus 13 trampoline slots (4 before 0.7.0), and the
Wasmtime backend traps `StackOverflow` at the interpreter's recursion depth and window instead of
its native stack, so both flavours stop a call chain at the same frame. Neither is fork-gated; the
bump is verified by replaying every historical runtime-upgrade payload through
`validate_system_runtime` on both flavours and by re-executing network history. The compiler
accepts the wide-arithmetic proposal (opcodes 90-93) unconditionally and nodes before 0.7.0 cannot
decode those opcodes, so every node must run this release before the WASM runtime or the
runtime-upgrade guest is rebuilt with an SDK on rWasm 0.7.x, and guests built with
`-C target-feature=+wide-arithmetic` come only after that. 0.7.1 also emits smaller `StackCheck`
reservations for functions with dead code and different active-segment table entries, so a module
compiled by the node differs byte for byte from the same hint compiled by an older on-chain
compiler; compare upgrade artifacts by hint-section hash, not by full module equality.

The pinned revision numbers the compiler's output in the third byte of a module (`RwasmVersion`): it
writes `3`, and runs `1`, which every compiler up to 0.7.3 wrote, as before. A stored contract keeps its
bytes, its hash and its version. The genesis build, the Wasm runtime and the runtime-upgrade contract
are three compilers, and all five workspaces patch rWasm to one revision, so that the same Wasm gives the
same bytes wherever it is compiled. Every node, enclave and proving program has to run a release that
knows a version before a runtime that writes it is activated. To a node that does not know it the module
is malformed: the deployment or the upgrade fails with `MalformedBuiltinParams`, where the other nodes
store the contract, and such a contract cannot be read from the state. A program that proves a block must end there
instead, since newer nodes may know the version.

---

## Execution contract

Fluentbase runtime executor owns:

- execution dispatch (contract mode vs system mode),
- call-id based recoverable contexts,
- `execute/resume/memory_read` bridge used by REVM interruption handler.

This is the concrete runtime-host handshake point used in every interruption cycle.

System runtimes are instantiated on Wasmtime through `WasmtimeExecutor::try_new`, so a hint that
fails to link or instantiate is reported as an `IllegalOpcode` admission error instead of panicking
the node.

Structured system-runtime outcomes are decoded completely before the host applies their effects.
Collection counts must fit the remaining encoded body before reservation or iteration; byte payloads
use checked zero-copy slices. These input-derived bounds also apply with bincode's legacy configuration,
so safety does not depend on a fixed envelope-size cap. Generic log readers without lookahead grow
their buffers only after reading the corresponding data. Existing envelope encodings, including
outcomes without the optional trailing touched-slot or transfer fields, remain supported.

An invalid envelope after a successful runtime exit halts the frame with `MalformedBuiltinParams`
and clears the raw envelope from return data. If execution already failed (for example, out of fuel),
the host preserves that failure reason. No buffered effects or preload refunds are applied on decode
failure; the existing frame rollback path handles any earlier execution effects.

---

## Why version bumps are risky

Fluentbase depends on exact rWasm behavior for:

- import ABI behavior,
- memory read/write safety semantics,
- trap/interruption behavior,
- fuel accounting details.

A dependency bump can silently change any of these.

---

## Required process on rWasm upgrade

1. bump dependency pins,
2. rerun interruption/resume e2e paths,
3. recheck allocation/bounds safety on memory helper paths,
4. verify gas/fuel settlement remains deterministic,
5. re-audit the invariant-violation halt paths on the rWASM↔REVM resume boundary
   (`crates/revm/src/executor.rs`: `execute_rwasm_resume`, `process_exec_result`,
   `process_execution_result`, `process_runtime_execution_outcome`;
   `crates/runtime/src/executor.rs`: `resume`,
   `memory_read`) — an upgrade that changes trap/interruption behavior may make these
   deterministic `UnknownError` halts reachable, and they must stay typed deterministic halts or
   block-execution errors, not panics. The default release profile unwinds while the reproducible
   profile aborts, so consensus behavior cannot rely on either panic strategy,
6. update docs in same PR.

If one of these steps is skipped, regressions can escape into consensus path.

## Curve dependency upgrades

`sp1-curves` is pinned to `=5.2.4`. The raw Weierstrass add/double syscalls validate
coordinate bounds, but do not require curve membership. Version 5.2.4 uses generic
field arithmetic for secp256k1; version 6.1.0 switches to `k256` point conversion and
unwraps the result in `sw_add_k256` and `sw_double_k256`. Reduced off-curve coordinates
that reach these syscalls can therefore panic the host after an unchecked upgrade.

Before changing the pin:

- Inspect the resolved implementation of curve addition, doubling and decompression
  for panics on off-curve points, infinity, equal points and unreduced coordinates.
- Run the runtime Weierstrass tests in release mode with both `std` and `std,wasmtime`.
  Keep `secp256k1_off_curve_inputs_preserve_arithmetic_without_panicking` passing;
  it covers reduced off-curve inputs that coordinate-bound checks permit today.
- Patch an incompatible dependency before adopting it. Rejecting previously accepted
  inputs is a protocol behavior change and requires explicit compatibility review,
  including proof/runtime agreement; a dependency bump must not silently introduce it.
- Recheck all workspace lockfiles and record the version and regression results in
  the upgrade PR.
