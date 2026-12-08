# Stateless hello world

A raw-frame Fluentbase SDK application. `main` writes exactly `Hello, World!` to the
output buffer. Invoke it with empty raw input; no blockchain-context header or
storage backend is needed. `deploy` is a no-op.

Build from the repository root:

```sh
rustup target add wasm32-unknown-unknown
cargo build --manifest-path examples/Cargo.toml -p fluentbase-examples-stateless-hello-world \
  --release --target wasm32-unknown-unknown --no-default-features --locked
```

The stateless API intentionally has no storage, chain-context or nested-call methods.
Cryptographic functions use `fluentbase_sdk::crypto` without a blockchain context.
A standalone host must enforce the corresponding syscall allowlist.
