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

`crates/types/src/chain_module.rs` is the one place that says how the chain compiles Wasm and what it
asks of a module that is brought in:

- the two entries of a module, `deploy` and `main` in this order, and the types their functions have;
  the runtime picks one by the state of the call,
- the memory-page limit of a contract and of a system runtime,
- what a module charges fuel for: a deployed contract for operators and bulk operations, with the
  linker's prices; the runtimes that the engine meters for their operators; every other contract of the
  genesis nothing,
- whether the module carries the Wasm it was compiled from. Those of the genesis and of an upgrade always
  do: a node with Wasmtime runs the Wasm of a system runtime, and `bins/runtime-upgrade` sends that of a
  release.

A module that the genesis build or an upgrade installs is held to the same rules by
`admit_rwasm_maybe_system`. The module alone decides, never the engine of a node.

Syscall fuel procedures (`crates/types/src/block_fuel.rs`) address the metered length parameter by
its position among the import's parameters, counted from the last one (`1`). Every metered Fluentbase
syscall takes only `i32` parameters.

The compiler refuses what no call could run: a function whose frame needs more than `MAX_STACK_SLOTS`
registers, a table above `N_MAX_TABLE_SIZE` (1024) entries, code longer than `N_DEFAULT_MAX_CODE_LEN`,
and a `deploy` or `main` of another type than the host calls. A bump that changes any of this changes
which Wasm can be deployed.

The third byte of a module is the version of the compiler's output. Fluentbase runs the register form,
`2`. The stack form, `1` and `3`, is refused with an error that names it: such a contract has to be
deployed again, and a genesis built anew. The genesis build, the Wasm runtime and the runtime-upgrade
contract are three compilers, and all five workspaces patch rWasm to one revision, so that the same Wasm
gives the same bytes wherever it is compiled. Every node, enclave and proving program has to run a release
that knows a version before a runtime that writes it is activated. To a node that does not know it the
module is malformed: the deployment or the upgrade fails with `MalformedBuiltinParams`, where the other
nodes store the contract, and such a contract cannot be read from the state. A program that proves a block
must not do that, since newer nodes may know the version: it builds `fluentbase-revm` with the feature
`proving` and ends without a result.

---

## Execution contract

Fluentbase runtime executor owns:

- execution dispatch (contract mode vs system mode),
- call-id based recoverable contexts,
- `execute/resume/memory_read` bridge used by REVM interruption handler.

This is the concrete runtime-host handshake point used in every interruption cycle.

The interpreter runs every contract, on every node. A system runtime runs on it too, unless
`fluentbase-runtime` is built with the feature `wasmtime`: then the runtime's source Wasm runs on Wasmtime,
if compiling it gives the stored module, and Wasmtime takes and starts it. Where it does not, the node
logs a warning and interprets the module. The stored module is what the chain agreed on; its source only
stands in for it.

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
