# Fluentbase SDK

The main library for developing contracts that run on the Fluentbase runtime. It
provides the core `SharedAPI` trait, entrypoint macros and a collection of types
used by contracts.

Key components:

- `basic_entrypoint!` macro which expands into the WASM entrypoint
- `SharedAPI` trait offering read/write access to storage and context
- `fluentbase-sdk-derive` macros for reducing boilerplate
- Re-export of common primitive types from `fluentbase-types`

Add this crate to your contract's `Cargo.toml` together with
`fluentbase-sdk-derive` and call `basic_entrypoint!` with your contract type.

This crate is part of the [Fluentbase](https://github.com/fluentlabs-xyz/fluentbase) project.


## Stateless applications

Use `StatelessAPI` and `stateless_entrypoint!` for raw input/output applications with no
blockchain state. Unlike `SharedAPI`, input starts at byte zero and contains no
`SharedContextInputV1` header. The API exposes reads, output writes, u64 fuel accounting,
exit codes and diagnostic logging. It omits storage, account/block context, events,
contract calls, resumptions and return data. Crypto remains available through the
existing `fluentbase_sdk::crypto` library.

```rust,ignore
#![no_std]
#![no_main]
extern crate alloc;
use fluentbase_sdk::{stateless_entrypoint, StatelessAPI};

pub fn hello_world(mut sdk: impl StatelessAPI) {
    sdk.write(b"Hello, World!");
}
stateless_entrypoint!(hello_world);
```

See [`examples/stateless-hello-world`](../../examples/stateless-hello-world).
`stateless_entrypoint!` exports `main` and an empty `deploy`, using the normal SDK
allocator and panic handler. Call `main` explicitly with raw input when running in a
zkVM. On-chain routing and context headers remain the responsibility of the host.
This API limits application capabilities at the trait level; it does not sandbox
untrusted Wasm. The host/zkVM must still allowlist imports, since low-level bindings
are public.
