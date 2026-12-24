use crate::{address, hex, Address, Bytes, B256, UNIVERSAL_TOKEN_MAGIC_BYTES, WASM_MAGIC_BYTES};

/// Address of the delegated **EVM runtime**.
///
/// Calls to this address are handled by the EVM execution engine rather than by
/// normal contract bytecode. In other words, this is a dispatcher target, not a
/// "deployed contract" in the usual sense.
pub const PRECOMPILE_EVM_RUNTIME: Address = address!("0x0000000000000000000000000000000000520001");

// `0x…520003` is reserved: it was allocated to the experimental SVM (Solana VM) runtime, which
// never shipped in any genesis and has been removed from the tree. The address holds no code and
// has no transaction history on any network, but it must not be reused for another runtime
// without a fork.

/// Address of the **Wrapped ETH** contract (ERC-20 compatible representation of native ETH).
///
/// Note: Not in use
pub const PRECOMPILE_UNUSED_4: Address = address!("0x0000000000000000000000000000000000520004");

/// Address of the **WebAuthn verifier** runtime.
///
/// This runtime validates WebAuthn assertions (passkeys / security keys).
pub const PRECOMPILE_WEBAUTHN_VERIFIER: Address =
    address!("0x0000000000000000000000000000000000520005");

// `0x…520006` is reserved: it hosted an OAuth2 verifier placeholder that only ever returned
// `UnreachableCodeReached`, and Fluent Testnet and Mainnet state still carry that code. No
// runtime is deployed there any more, and the address must not be reused for another runtime
// without a fork.

/// Address of the **Nitro verifier** runtime.
///
/// Intended for validating attestations produced by AWS Nitro Enclaves (or compatible TEEs).
pub const PRECOMPILE_NITRO_VERIFIER: Address =
    address!("0x0000000000000000000000000000000000520007");

/// Address of the delegated **Universal Token runtime**.
///
/// This runtime implements the Universal Token Standard (ERC20 + SPL),
/// and is executed by the system runtime instead of normal contract bytecode.
pub const PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME: Address =
    address!("0x0000000000000000000000000000000000520008");

/// Address of the delegated **Wasm runtime**.
///
/// Contracts that are recognized as Wasm/rWasm are dispatched here.
pub const PRECOMPILE_WASM_RUNTIME: Address = address!("0x0000000000000000000000000000000000520009");

/// A precompile smart contract that handles runtime upgrades.
pub const PRECOMPILE_RUNTIME_UPGRADE: Address =
    address!("0x0000000000000000000000000000000000520010");

/// A precompile smart contract that can deploy child contracts using CREATE/CREATE2.
pub const PRECOMPILE_CREATE2_FACTORY: Address =
    address!("0x4e59b44847b379578588920cA78FbF26c0B4956C");
pub const PRECOMPILE_CREATE2_FACTORY_DEPLOYER: Address =
    address!("0x3fab184622dc19b6109349b94811493bf2a45362");

/// A precompile smart contract that handles the bridge.
///
/// This address is pre-calculated based on the bridge deployer.
pub const PRECOMPILE_ROLLUP_BRIDGE: Address =
    address!("0x9CAcf613fC29015893728563f423fD26dCdB8Ddc");
pub const PRECOMPILE_ROLLUP_BRIDGE_DEPLOYER: Address =
    address!("0x482582979C9125abAb5a06F0E196E8F4015bF77A");

/// A precompile smart contract that handles fee management.
pub const PRECOMPILE_FEE_MANAGER: Address = address!("0x0000000000000000000000000000000000520fee");

/// EIP-2935 system contract / precompile address (as specified by the EIP).
///
/// Kept as a standalone constant so fork-activation logic can include/exclude it.
pub const PRECOMPILE_EIP2935: Address = address!("0x0000F90827F1C53a10cb7A02335B175320002935");

/// EIP-7951 system contract / precompile address (as specified by the EIP).
pub const PRECOMPILE_EIP7951: Address = address!("0x0000000000000000000000000000000000000100");

/// Constructs an EVM-style precompile address from its canonical last byte.
///
/// Ethereum precompiles live at addresses `0x000..0001` to `0x000..0011`.
/// Encoding them via the last byte keeps the mapping explicit and cheap.
const fn evm_address(value: u8) -> Address {
    Address::with_last_byte(value)
}

/// `ecrecover` precompile (EVM address 0x01).
pub const PRECOMPILE_SECP256K1_RECOVER: Address = evm_address(0x01);
/// `sha256` precompile (EVM address 0x02).
pub const PRECOMPILE_SHA256: Address = evm_address(0x02);
/// `ripemd160` precompile (EVM address 0x03).
pub const PRECOMPILE_RIPEMD160: Address = evm_address(0x03);
/// Identity precompile (copies input to output) (EVM address 0x04).
pub const PRECOMPILE_IDENTITY: Address = evm_address(0x04);
/// Big modular exponentiation precompile (EVM address 0x05).
pub const PRECOMPILE_BIG_MODEXP: Address = evm_address(0x05);
/// BN254 (a.k.a. alt_bn128) addition precompile (EVM address 0x06).
pub const PRECOMPILE_BN256_ADD: Address = evm_address(0x06);
/// BN254 (a.k.a. alt_bn128) multiplication precompile (EVM address 0x07).
pub const PRECOMPILE_BN256_MUL: Address = evm_address(0x07);
/// BN254 (a.k.a. alt_bn128) pairing check precompile (EVM address 0x08).
pub const PRECOMPILE_BN256_PAIR: Address = evm_address(0x08);
/// BLAKE2 compression function precompile (EVM address 0x09).
pub const PRECOMPILE_BLAKE2F: Address = evm_address(0x09);
/// KZG point evaluation precompile (EVM address 0x0a).
pub const PRECOMPILE_KZG_POINT_EVALUATION: Address = evm_address(0x0a);
/// BLS12-381 G1 add precompile (EVM address 0x0b).
pub const PRECOMPILE_BLS12_381_G1_ADD: Address = evm_address(0x0b);
/// BLS12-381 G1 MSM (multi-scalar multiplication) precompile (EVM address 0x0c).
pub const PRECOMPILE_BLS12_381_G1_MSM: Address = evm_address(0x0c);
/// BLS12-381 G2 add precompile (EVM address 0x0d).
pub const PRECOMPILE_BLS12_381_G2_ADD: Address = evm_address(0x0d);
/// BLS12-381 G2 MSM (multi-scalar multiplication) precompile (EVM address 0x0e).
pub const PRECOMPILE_BLS12_381_G2_MSM: Address = evm_address(0x0e);
/// BLS12-381 pairing check precompile (EVM address 0x0f).
pub const PRECOMPILE_BLS12_381_PAIRING: Address = evm_address(0x0f);
/// BLS12-381 map-to-G1 precompile (EVM address 0x10).
pub const PRECOMPILE_BLS12_381_MAP_G1: Address = evm_address(0x10);
/// BLS12-381 map-to-G2 precompile (EVM address 0x11).
pub const PRECOMPILE_BLS12_381_MAP_G2: Address = evm_address(0x11);

/// Addresses whose execution is delegated to the **system runtime** implementation.
///
/// This is a narrower set than `PRECOMPILE_ADDRESSES`: some system contracts may
/// exist, but not be executed by the system runtime (or may be feature/fork gated).
///
/// The Ethereum precompile addresses stay in the set although the node serves them with revm's
/// native precompiles: the live networks still hold the historical rWASM guests there, and a
/// runtime upgrade aimed at one of them must still compile and validate as a system runtime.
pub const EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES: &[Address] = &[
    PRECOMPILE_BIG_MODEXP,
    PRECOMPILE_BLAKE2F,
    PRECOMPILE_BLS12_381_G1_ADD,
    PRECOMPILE_BLS12_381_G1_MSM,
    PRECOMPILE_BLS12_381_G2_ADD,
    PRECOMPILE_BLS12_381_G2_MSM,
    PRECOMPILE_BLS12_381_MAP_G1,
    PRECOMPILE_BLS12_381_MAP_G2,
    PRECOMPILE_BLS12_381_PAIRING,
    PRECOMPILE_BN256_ADD,
    PRECOMPILE_BN256_MUL,
    PRECOMPILE_BN256_PAIR,
    // PRECOMPILE_EIP2935,
    PRECOMPILE_EIP7951,
    PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME,
    PRECOMPILE_EVM_RUNTIME,
    PRECOMPILE_IDENTITY,
    PRECOMPILE_KZG_POINT_EVALUATION,
    PRECOMPILE_NITRO_VERIFIER,
    PRECOMPILE_RIPEMD160,
    PRECOMPILE_SECP256K1_RECOVER,
    PRECOMPILE_SHA256,
    PRECOMPILE_WASM_RUNTIME,
    PRECOMPILE_WEBAUTHN_VERIFIER,
];

/// Returns `true` if `address` should be executed by the system runtime.
///
/// This is a separate list from `PRECOMPILE_ADDRESSES` because:
/// - some addresses may exist but be disabled until a fork activates them
/// - some addresses may be routed via different execution strategies
pub fn is_execute_using_system_runtime(address: &Address) -> bool {
    const TAILS: [u32; EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES.len()] =
        distinct_tails(EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES);
    contains(EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES, &TAILS, address)
}

/// Addresses whose execution is metered by the engine.
///
/// These runtimes execute with `consume_fuel=true`, so every instruction is charged by the
/// engine. They must not add static execution charges of their own, otherwise the same work is
/// paid for twice (see `docs/04-gas-and-fuel.md`). Membership is consensus-critical: changing it
/// changes gas for every historical call to the address.
pub const ENGINE_METERED_PRECOMPILES: &[Address] = &[
    PRECOMPILE_NITRO_VERIFIER,
    PRECOMPILE_WASM_RUNTIME,
    PRECOMPILE_WEBAUTHN_VERIFIER,
    PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME,
];

/// Returns `true` if the contract at `address` should be charged fuel by the runtime.
pub fn is_engine_metered_precompile(address: &Address) -> bool {
    const TAILS: [u32; ENGINE_METERED_PRECOMPILES.len()] =
        distinct_tails(ENGINE_METERED_PRECOMPILES);
    contains(ENGINE_METERED_PRECOMPILES, &TAILS, address)
}

/// The last three bytes of an address. Two are not enough to tell the runtimes apart: `0x01` and
/// `0x520001` share them.
const fn tail(address: &Address) -> u32 {
    let bytes = &address.0 .0;
    u32::from_be_bytes([0, bytes[17], bytes[18], bytes[19]])
}

/// The tail of each address. It does not compile when two of them are the same, since [`contains`]
/// would then never find the second.
const fn distinct_tails<const N: usize>(addresses: &[Address]) -> [u32; N] {
    let mut tails = [0; N];
    let mut i = 0;
    while i < N {
        tails[i] = tail(&addresses[i]);
        let mut j = 0;
        while j < i {
            assert!(
                tails[j] != tails[i],
                "two addresses end with the same bytes"
            );
            j += 1;
        }
        i += 1;
    }
    tails
}

/// `addresses.contains(address)`, but with one comparison of whole addresses at most: in a proof
/// each of them is a call of `memcmp`.
///
/// DANGER: the tail only says which address to compare with. An answer from the tail alone would
/// give an account that anybody can create the way of execution and the gas of a system runtime.
fn contains<const N: usize>(addresses: &[Address], tails: &[u32; N], address: &Address) -> bool {
    let tail = tail(address);
    let place = tails.iter().position(|candidate| *candidate == tail);
    place.is_some_and(|place| addresses[place] == *address)
}

/// Resolves and returns the account owner `Address` based on the provided input byte slice.
///
/// # Parameters
/// - `input`: A byte slice (`&[u8]`) used to determine the runtime owner. The function
///   inspects the beginning of the `input` slice to match specific magic byte sequences
///   associated with predefined runtime owners.
///
/// # Notes
/// - This function provides a mechanism to associate specific runtime types with accounts
///   based on their initialization input data.
pub fn resolve_precompiled_runtime_from_input(input: &[u8]) -> Address {
    if input.len() > WASM_MAGIC_BYTES.len() && input[..WASM_MAGIC_BYTES.len()] == WASM_MAGIC_BYTES {
        return PRECOMPILE_WASM_RUNTIME;
    }
    if input.len() > UNIVERSAL_TOKEN_MAGIC_BYTES.len()
        && input[..UNIVERSAL_TOKEN_MAGIC_BYTES.len()] == UNIVERSAL_TOKEN_MAGIC_BYTES
    {
        PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME
    } else {
        PRECOMPILE_EVM_RUNTIME
    }
}

/// Bootstrap owner of the runtime-upgrade contract: allowed to update the code of arbitrary
/// accounts while the contract's owner slot is still empty.
///
/// This is the "admin" for genesis/state upgrade operations and should be treated as highly
/// privileged. It is a launch-only default: once a chain is live the owner must be moved to a
/// multisig with `changeOwner`, and to a different key than the fee-manager owner, so that one
/// key compromise cannot yield both system-code installation and treasury withdrawal (see
/// `docs/06-runtime-upgrade.md`, "Bootstrap authorities").
///
/// The value is compiled into the contract bytecode and read by every network whose owner slot
/// is still empty, so changing it changes who owns the role on such a network at its next
/// contract upgrade.
pub const DEFAULT_UPDATE_GENESIS_AUTH: Address =
    address!("0xa7bf6a9168fe8a111307b7c94b8883fe02b30934");

/// Bootstrap owner of the fee-manager contract, read while its owner slot is still empty.
///
/// Currently the same launch key as [`DEFAULT_UPDATE_GENESIS_AUTH`]. The launch runbook must
/// reassign it to a treasury multisig distinct from the upgrade owner before the chain is exposed
/// (see `docs/06-runtime-upgrade.md`, "Bootstrap authorities"); changing the value here has the
/// same consensus caveat as the upgrade authority.
pub const DEFAULT_FEE_MANAGER_AUTH: Address =
    address!("0xa7bf6a9168fe8a111307b7c94b8883fe02b30934");

/// Transaction calldata prefix for **genesis update**.
/// Versioning allows introducing new update semantics without ambiguity.
///
/// Hash of: `upgradeTo(address,uint256,string,bytes)`
pub const UPDATE_GENESIS_PREFIX: [u8; 4] = hex!("0x288fb3b8");

#[derive(Debug, Clone)]
pub struct GenesisContract {
    /// Human-readable name of the genesis contract (used for manifests/debugging).
    pub name: &'static str,

    /// rWasm bytecode as stored in state at genesis.
    pub rwasm_bytecode: Bytes,

    /// Hash of `rwasm_bytecode`.
    ///
    /// Stored explicitly for determinism and to avoid recomputation.
    pub rwasm_bytecode_hash: B256,

    /// Address at which the contract is deployed at genesis.
    pub address: Address,
}

/// Returns `true` if `address` corresponds to a delegated runtime dispatcher.
///
/// Delegated runtimes are handled specially by the executor (they are not normal
/// bytecode-bearing contracts).
pub fn is_delegated_runtime_address(address: &Address) -> bool {
    address == &PRECOMPILE_EVM_RUNTIME
        || address == &PRECOMPILE_UNIVERSAL_TOKEN_RUNTIME
        || address == &PRECOMPILE_WASM_RUNTIME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_runtimes_are_told_from_their_neighbours() {
        type Lookup = fn(&Address) -> bool;
        let lookups: [(&[Address], Lookup); 2] = [
            (
                EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES,
                is_execute_using_system_runtime,
            ),
            (ENGINE_METERED_PRECOMPILES, is_engine_metered_precompile),
        ];
        for (list, lookup) in lookups {
            for address in EXECUTE_USING_SYSTEM_RUNTIME_ADDRESSES {
                assert_eq!(lookup(address), list.contains(address), "{address}");
                for (place, change) in (0..20).flat_map(|i| (1..=255).map(move |x| (i, x))) {
                    let mut other = *address;
                    other[place] ^= change;
                    assert_eq!(lookup(&other), list.contains(&other), "{other}");
                }
            }
        }
    }
}
