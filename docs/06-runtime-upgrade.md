# Runtime Upgrade

Runtime upgrade is a privileged control plane.
It exists so chain operators can replace system runtime bytecode, but it must stay tightly constrained.

## High-level flow

1. Governance owner calls runtime-upgrade contract.
2. Input wasm is validated and compiled to rWasm.
3. Contract invokes native upgrade syscall with target address + the bytes of the rWasm module.
4. Host side verifies caller path and installs new code at target.
5. Upgrade emits target/genesis refs/code hash.

---

## Contract-level controls

Upgrade contract exposes:

- `upgradeTo(...)`
- `upgradeEvmTo(...)`
- `planUpgrade(...)`
- `upgradeToPlanned(...)`
- `changeOwner(...)`
- `owner()`
- `renounceOwnership()`

Key behavior:
- only owner can upgrade,
- `upgradeTo(...)` emits `RuntimeUpgraded`,
- `upgradeEvmTo(...)` is the same owner-only path for Solidity system contracts: it installs EVM
  bytecode through the native EVM runtime-upgrade syscall and emits `RuntimeUpgraded` with the
  keccak256 of the installed bytes,
- `planUpgrade(...)` lets the owner pre-authorize a release batch as exact `(target, raw WASM
  hash)` pairs plus release metadata and an authorized upgrador,
- `upgradeToPlanned(...)` can be called only by that upgrador and only for a stored target/hash
  pair; the pair is removed after successful installation to prevent replay,
- planned upgrades bind hashes to target addresses so a delegated upgrader cannot reuse approved
  bytecode against the wrong system contract,
- zero owner assignment is rejected by `changeOwner`,
- renounce sets owner to system address,
- default owner fallback is defined for unset state.

---

## Host-side enforcement

Upgrade syscall handler enforces:

- not callable in static context,
- allowed only via runtime-upgrade precompile execution path,
- payload must decode correctly,
- the bytecode is exactly one rWasm module, with nothing behind it,
- the module keeps the rules of the target address (`admit_rwasm_maybe_system` in
  `crates/types/src/chain_module.rs`): its two entries have the types that the host calls, a system
  runtime has a `main`, its imports are functions of the host without a price of their own, it charges
  fuel as the contracts of that address do, its memory stays under the limit of the address, and it
  starts without a trap,
- target account is loaded and code is replaced deterministically.

This enforcement is the final security boundary; contract-side checks alone are not enough.

The module alone decides, so every node gives the same answer, whichever engine it runs. The genesis
build and the preflight of the runtime-upgrade CLI ask the same function. The EVM upgrade syscall installs
analyzed EVM bytecode, so it has the EVM's own validation instead.

A module that breaks a rule returns `MalformedBuiltinParams` before any account code is replaced. Stored
code that is not a module at all cannot come from an upgrade or a deployment, and ends the execution of
the block.

---

## Bootstrap authorities

Two privileged roles ship with a compiled-in bootstrap owner that applies only while the owner
slot of the contract is still empty:

- runtime-upgrade (`PRECOMPILE_RUNTIME_UPGRADE`) falls back to `DEFAULT_UPDATE_GENESIS_AUTH` and
  controls code installation on any account,
- fee-manager (`PRECOMPILE_FEE_MANAGER`) falls back to `DEFAULT_FEE_MANAGER_AUTH` and controls
  the fee treasury.

Both defaults are the same launch key, so a network that keeps them is one key compromise away
from arbitrary system-code installation and treasury withdrawal at once. The launch runbook must
separate the roles before the network is exposed:

1. From the bootstrap key, call `changeOwner(address)` on the runtime-upgrade contract with the
   upgrade multisig.
2. From the bootstrap key, call `changeOwner(address)` on the fee-manager contract with a
   treasury multisig that is a different key from the upgrade multisig.
3. Read `owner()` on both contracts: neither may return the bootstrap key, and the two owners
   must differ.

`changeOwner` rejects the zero address on both contracts, so a written owner slot never falls back
to the bootstrap key again; only an explicit transfer naming that key restores it. The e2e suite
pins this rotation in `e2e/runtime/src/bootstrap_authority.rs`.

The bootstrap constants are compiled into the contract bytecode and are read by every network
whose owner slot is still empty. Changing either value therefore changes who owns that role on such
a network as soon as the contract is upgraded there; write the slot explicitly (steps 1-2) on every
live network before rotating a constant.

---

## Legacy testnet-only hook

There is an explicit temporary testnet hook path for legacy upgrade behavior.
It is chain-id gated and documented as temporary.

Treat it as compatibility debt, not target architecture.

---

## Runtime-upgrade CLI

The `runtime-upgrade` CLI prepares upgrade transactions from a Fluentbase release genesis file.
It downloads `genesis-<release-tag>.json.gz`, extracts the target WASM bytecode, compares it with
the current chain state, and builds calls to the runtime-upgrade precompile.

The CLI always uses the runtime-upgrade precompile path:

- transaction `to` is `PRECOMPILE_RUNTIME_UPGRADE`,
- calldata is `UPDATE_GENESIS_PREFIX` followed by ABI-encoded
  `(target, genesisHash, genesisVersion, wasmBytecode)`,
- legacy direct-to-target upgrade calldata is not supported.

Build the CLI before use:

```bash
cargo build -p fluentbase-runtime-upgrade --bin runtime-upgrade
```

Generate a Safe Transaction Builder bundle without signing or broadcasting:

```bash
cargo run -p fluentbase-runtime-upgrade --bin runtime-upgrade -- \
  --genesis <release-tag> \
  --test \
  --contract PRECOMPILE_EVM_RUNTIME \
  --safe-bundle /tmp/runtime-upgrade.json
```

Use `--dev` for devnet, `--test` for testnet, `--local` for `http://localhost:8545`, or
`--rpc <url>` for a custom endpoint. To prepare every known contract, omit `--contract` and confirm
the prompt:

```bash
cargo run -p fluentbase-runtime-upgrade --bin runtime-upgrade -- \
  --genesis <release-tag> \
  --test \
  --safe-bundle /tmp/runtime-upgrade-all.json
```

Print a signed raw transaction instead of broadcasting. The signer comes from `--private-key`,
`PRIVATE_KEY`, or an interactive hidden prompt:

```bash
PRIVATE_KEY=<hex-private-key> \
cargo run -p fluentbase-runtime-upgrade --bin runtime-upgrade -- \
  --genesis <release-tag> \
  --test \
  --contract PRECOMPILE_EVM_RUNTIME \
  --print-raw-tx
```

Broadcast directly only after validating the generated transaction data and signer:

```bash
PRIVATE_KEY=<hex-private-key> \
cargo run -p fluentbase-runtime-upgrade --bin runtime-upgrade -- \
  --genesis <release-tag> \
  --test \
  --contract PRECOMPILE_EVM_RUNTIME
```

Use `--gas-limit <gas>` when the target network requires an explicit gas limit.

---

## Operational expectations

For real upgrades:

- produce deterministic build artifacts,
- publish target-address-to-WASM-hash pairs for planned releases,
- use multisig/operator quorum controls,
- roll out to all nodes coherently,
- verify post-upgrade code hash and runtime behavior,
- keep audit trail of who upgraded what and when.

Runtime upgrade changes consensus behavior; treat every upgrade as fork-critical change management.
