# Root-owned execution sessions

`fluentbase_runtime::session::RootExecutionSession` is an opt-in scheduler for an STF
that runs admitted rWasm applications and services their interruptions outside the VM.
The STF owns code resolution, authorization, shared state and journal checkpoints.

The existing `RuntimeExecutor`, default thread-local executor, SDK imports and REVM
builders retain their behavior. Existing contracts keep the same `_exec` and `_resume`
ABI. Node execution does not switch to this scheduler automatically. No REVM fork,
bytecode format, genesis, gas schedule or generated runtime artifact changes are needed.

## State transitions

The new API returns an `ExecutionStep`:

- `Yielded(SuspendedExecution)`: an application called `_exec`. Inspect `request()` to
  classify and authorize the target. For a host operation, call `resume(HostResponse)`.
  For an admitted application, open a child journal checkpoint and call `call(resolver)`.
- `Returned(ReturnedExecution)`: a nested application finished. Commit or revert its
  checkpoint according to `result()` **before** calling `resume_parent()`.
- `Finished(InvocationResult)`: the initial application completed. Settle the root's
  checkpoint, gas and transaction outcome in the STF.

Suspensions and child returns own the runtime stores and parent stack by value. They
are not cloneable, accept no external call ID, and are consumed on resume. This prevents
replaying a continuation or applying an ID from another execution session. Dropping an
owner cancels its VM frames. The STF must also revert its outer journal checkpoint on
cancellation or an error; dropping a VM owner does not undo external state writes.

The root is the Rust caller. All application guests start at depth one or higher, so
untrusted applications still receive `RootCallOnly` when invoking `_resume`. The old
Wasm depth-zero root-continuation path remains gated. The new API uses root-owned Rust
capabilities instead of enabling that legacy path.

## Code preimages

`CodePreimages` supplies canonical application bytecode by hash. Native nodes can use
storage; provers must use authenticated witnesses. A missing preimage is an explicit
error, not an empty program or a contract revert caused by cache residency.

Each cold resolution verifies the canonical Keccak hash, code size and bounded rWasm
encoding before placing the module in a private, bounded LRU. A warm resolution reuses
the authenticated module. Eviction triggers resolution again; it does not change valid
execution results. Resumption uses the saved runtime without resolving code again.

Preimages must come from the chain's compiler/admission policy. Encoding validation
and hash verification do not establish that arbitrary hand-written rWasm was admitted.
The bytecode limit follows `RWASM_MAX_CODE_SIZE`. These application invocations run in
contract mode, even if a hash identifies code also installed at a privileged address.

`fluentbase_revm::preimages::JournalCodePreimages` resolves uncommitted deployed or
upgraded code from the current journal before consulting `Database::code_by_hash`.
Construct a temporary resolver for each lookup, releasing the journal borrow before
executing a VM or handling shared-state requests. Existing REVM execution types and
core generics do not need an additional resolver argument.

A hash-to-code preimage is immutable; account-to-code mappings are journaled state.
After a revert, an already authenticated blob may remain cached, but an account call
must obtain its code hash and permissions from the current journal again. Raw
`SuspendedExecution::call` is an application invocation, not an Ethereum CALL: it does
not change caller/address/storage authority or apply ownership/delegation rules.
Account CALL/CREATE, EIP-7702 and ownable-runtime routing continue using REVM's existing
execution path.

## Fuel and host policy

`HostResponse` carries output, a final exit status, consumed fuel and a signed refund.
The scheduler rejects a positive continuation ID as a host status and rejects a charge
above the yielded allowance. It checks aggregate consumption/refund arithmetic. Child
fuel is charged to its parent once, independently of the VM's subsequent instruction
cost, and the original 16-byte guest fuel/refund tuple is preserved.

The STF must authorize each request and validate/prioritize its host-side charges
before expensive reads or state changes. It owns syscall pricing, static-call rules,
account permissions and gas-to-fuel conversion. The scheduler does not install a new
chain gas policy. Application memory is bounded across suspended parents using the
existing in-flight memory limit, configurable with `with_memory_limit`.

Do not turn a yield into a transaction return or a database error. Keep the parent
checkpoint open, service the request, and resume the same owned execution. Resolution
errors release the VM session; the STF decides how an unavailable witness or host fault
is represented at its own transaction/proof boundary.

## Runnable example and checks

```sh
RUSTC_WRAPPER= cargo run --locked -p fluentbase-revm --example root_session
RUSTC_WRAPPER= cargo test --locked -p fluentbase-runtime -p fluentbase-revm --all-targets
```

The [example](../crates/revm/examples/root_session.rs) runs A -> B -> C with separate
application memories and a shared REVM journal. A writes 1; B observes 1 and writes 2;
C observes 2, writes 3 and reverts; B observes the restored 2 and writes 4; A observes 4.
An outer rollback restores the original 7. Its fixed host charge is illustrative, not
Fluent's production syscall pricing.

Regression tests compare the old executor and new session's output/fuel, preserve a
legacy continuation while a new session is created and dropped, interleave independent
sessions, exercise the existing depth limit, verify the guest fuel tuple and root-only
resume guard, and reject malformed preimages, invalid memory ranges and oversized host
charges. Journal tests cover cold lookups, uncommitted deployments and code rollback.
