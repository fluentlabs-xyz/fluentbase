//! Immutable code identity for already-admitted rWasm. Encoding checks are not Wasm admission.
use fluentbase_types::{keccak256, Address, Bytes, B256};
use rwasm::v2::{DecodeError, Error, Module};
use std::{
    cell::RefCell,
    collections::{btree_map::Entry, BTreeMap},
    sync::{Arc, OnceLock},
};

type Decoded = Result<Arc<Module>, VerifiedCodeError>;

#[derive(Clone, Debug)]
pub struct VerifiedCode {
    raw: Bytes,
    hash: B256,
    /// What the raw bytes decode to, for this handle and all its clones, once one has asked.
    module: Arc<OnceLock<Decoded>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedCodeError {
    HashMismatch,
    MalformedCode,
    /// A module of this version of the stack form, which nothing runs any more.
    StackForm(u8),
}
impl core::fmt::Display for VerifiedCodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::StackForm(version) => Error::Decode(DecodeError::StackForm(*version)).fmt(f),
            Self::HashMismatch | Self::MalformedCode => write!(f, "verified code: {self:?}"),
        }
    }
}
impl std::error::Error for VerifiedCodeError {}
impl VerifiedCode {
    /// Checks the exact raw identity. The bytes are not decoded: [`Self::module`] does that.
    /// Callers must still enforce the chain's code-admission policy; this handle grants no address
    /// or system privileges.
    ///
    /// DANGER: what a handle states is that these bytes have this hash, and an executor may run a
    /// code by the hash alone. No handle may exist whose hash was not taken from its bytes.
    pub fn new(raw: Bytes, expected: B256) -> Result<Self, VerifiedCodeError> {
        let code = Self::from_raw(raw);
        if code.hash != expected {
            return Err(VerifiedCodeError::HashMismatch);
        }
        Ok(code)
    }
    /// The handle of `raw`, whatever its length: the chain leaves a system runtime free of the
    /// limit that it has for a contract.
    pub fn from_raw(raw: Bytes) -> Self {
        Self {
            hash: keccak256(&raw),
            raw,
            module: Arc::default(),
        }
    }
    pub fn raw(&self) -> &Bytes {
        &self.raw
    }
    /// The module of the code, decoded by the first call.
    ///
    /// # Errors
    ///
    /// When the bytes are not one module and nothing else. A node cannot run such code, so whoever
    /// wanted to run it must end the run and not make a result of the error.
    pub fn module(&self) -> Result<&Arc<Module>, VerifiedCodeError> {
        let decode = || {
            let module = Module::decode(&self.raw).map_err(|error| match error {
                Error::Decode(DecodeError::StackForm(version)) => {
                    VerifiedCodeError::StackForm(version)
                }
                _ => VerifiedCodeError::MalformedCode,
            })?;
            Ok(Arc::new(module))
        };
        self.module
            .get_or_init(decode)
            .as_ref()
            .map_err(Clone::clone)
    }
    pub fn hash(&self) -> B256 {
        self.hash
    }
}
/// What the first bytes of a code say that it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
    Wasm,
    /// The account of a contract that this system runtime runs: an EVM contract, a token.
    Owned(Address),
    /// The account runs the code of this address.
    Delegation(Address),
    /// EVM code that no runtime owns.
    Legacy,
}
/// What can be said of a code without the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownCode {
    pub length: usize,
    pub kind: CodeKind,
}
#[derive(Default)]
struct Catalogue {
    hashes: BTreeMap<B256, VerifiedCode>,
    // Identity of immutable shared Bytes allocations, never serialized or used for consensus.
    // A miss falls back to hashing the actual bytes. No unverified hash can enter this index.
    allocations: BTreeMap<(usize, usize), B256>,
    /// What is known of codes, also of those that are here no more.
    known: BTreeMap<B256, KnownCode>,
}
fn allocation(raw: &[u8]) -> (usize, usize) {
    (raw.as_ptr() as usize, raw.len())
}
impl Catalogue {
    fn add(&mut self, code: &VerifiedCode) {
        // A second handle of the same code is left out whole: its allocation may end before the
        // scope does, and another code may then lie at its address.
        if let Entry::Vacant(entry) = self.hashes.entry(code.hash) {
            self.allocations.insert(allocation(&code.raw), code.hash);
            entry.insert(code.clone());
        }
    }
    fn forget(&mut self, hash: B256) {
        if let Some(code) = self.hashes.remove(&hash) {
            self.allocations.remove(&allocation(&code.raw));
        }
    }
}
thread_local! { static CODES: RefCell<Option<Catalogue>> = const { RefCell::new(None) }; }
/// Install authenticated code for one root execution. Nested scopes and unwind restore the
/// previous catalogue. Address-to-code routing must continue to consult current journal state.
///
/// While `run` is on, [`add_verified_code`] and [`forget_verified_code`] change the catalogue.
pub fn with_verified_codes<T>(codes: &[VerifiedCode], run: impl FnOnce() -> T) -> T {
    let mut catalogue = Catalogue::default();
    codes.iter().for_each(|code| catalogue.add(code));
    struct Restore(Option<Catalogue>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CODES.with(|codes| *codes.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CODES.with(|codes| codes.borrow_mut().replace(catalogue)));
    run()
}
/// Outside of a scope there is no catalogue, and nothing happens.
fn change(change: impl FnOnce(&mut Catalogue)) {
    CODES.with(|codes| {
        if let Some(codes) = codes.borrow_mut().as_mut() {
            change(codes);
        }
    });
}
/// Adds `code` to the catalogue of the innermost scope.
pub fn add_verified_code(code: &VerifiedCode) {
    change(|codes| codes.add(code));
}
/// Takes the code of `hash` out of the catalogue of the innermost scope, which holds no clone of it
/// or of its module any more. What is known of it stays.
pub fn forget_verified_code(hash: B256) {
    change(|codes| codes.forget(hash));
}
/// Remembers for the innermost scope how long the code of `hash` is and of which kind.
///
/// DANGER: nothing holds this against the code. The caller has taken the hash of the bytes that say
/// so, or has the claim held by another before the result of the run counts for anything.
pub fn remember_code(hash: B256, code: KnownCode) {
    change(|codes| {
        codes.known.insert(hash, code);
    });
}
/// The length and the kind of the code of `hash`, if the scope has met it, without the code.
///
/// None says nothing of the code: whoever needs them then loads the code.
pub fn known_code(hash: B256) -> Option<KnownCode> {
    CODES.with(|codes| codes.borrow().as_ref()?.known.get(&hash).copied())
}
pub fn verified_code(hash: B256) -> Option<VerifiedCode> {
    CODES.with(|codes| codes.borrow().as_ref()?.hashes.get(&hash).cloned())
}
/// Reuse verification only for the identical immutable allocation. Equal bytes in a different
/// allocation are a miss, so callers must hash them normally. The catalogue owns the bytes
/// throughout the scope, preventing address reuse from matching unrelated data.
pub fn verified_code_for_raw(raw: &[u8]) -> Option<VerifiedCode> {
    CODES.with(|codes| {
        let codes = codes.borrow();
        let codes = codes.as_ref()?;
        let hash = codes.allocations.get(&allocation(raw))?;
        codes.hashes.get(hash).cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_contract_module;
    use fluentbase_types::RWASM_MAX_CODE_SIZE;

    fn empty() -> Arc<Module> {
        test_contract_module("(module)")
    }

    #[test]
    fn legacy_executor_defaults_match_verified_execution() {
        use crate::{RuntimeContext, RuntimeExecutor};
        use fluentbase_types::{Address, BytecodeOrHash, STATE_MAIN};
        let module = test_contract_module("(module (func (export \"main\")))");
        let code = VerifiedCode::from_raw(module.encode().into());
        let context = RuntimeContext::default()
            .with_call_depth(1)
            .with_state(STATE_MAIN)
            .with_fuel_limit(100_000);
        let mut executor = crate::default_runtime_executor();
        let legacy = executor.execute(
            BytecodeOrHash::Bytecode {
                bytecode: module,
                hash: code.hash(),
                address: Address::ZERO,
            },
            context.clone(),
        );
        let verified = with_verified_codes(core::slice::from_ref(&code), || {
            executor.execute_verified(&code, Address::ZERO, context)
        });
        assert_eq!(
            (
                legacy.exit_code,
                legacy.fuel_consumed,
                legacy.fuel_refunded,
                legacy.output
            ),
            (
                verified.exit_code,
                verified.fuel_consumed,
                verified.fuel_refunded,
                verified.output
            )
        );
    }
    #[test]
    fn code_is_decoded_once_for_all_its_clones_and_as_a_node_does() {
        let module = empty();
        let raw = module.encode();
        let code = VerifiedCode::from_raw(raw.clone().into());
        assert!(
            code.module.get().is_none(),
            "decoded before it was asked for"
        );
        let clone = code.clone();
        assert_eq!(clone.module(), Ok(&module));
        assert_eq!(code.module.get(), Some(&Ok(module.clone())));

        let trailing = [&raw[..], &[0]].concat();
        for bytes in [b"bad".to_vec(), raw[..raw.len() - 1].to_vec(), trailing] {
            let code = VerifiedCode::from_raw(bytes.into());
            assert_eq!(code.module(), Err(VerifiedCodeError::MalformedCode));
            assert_eq!(code.module(), Err(VerifiedCodeError::MalformedCode));
        }
    }
    #[test]
    fn running_code_that_does_not_decode_ends_the_run() {
        use crate::{RuntimeContext, RuntimeExecutor};
        use fluentbase_types::{Address, BytecodeOrHash};
        type Run = fn(&VerifiedCode);
        let runs: [Run; 3] = [
            |code| {
                let context = RuntimeContext::default();
                crate::default_runtime_executor().execute_verified(code, Address::ZERO, context);
            },
            |code| crate::default_runtime_executor().warmup_verified(code, Address::ZERO),
            |code| {
                with_verified_codes(core::slice::from_ref(code), || {
                    let hash = BytecodeOrHash::Hash(code.hash());
                    crate::default_runtime_executor().execute(hash, RuntimeContext::default())
                });
            },
        ];
        let codes = [
            (&b"bad"[..], "verified code: MalformedCode"),
            (
                &[0xef, 0x52, 1],
                "a module of the stack form, version 1; deploy it again",
            ),
        ];
        for (raw, why) in codes {
            let code = VerifiedCode::from_raw(Bytes::from_static(raw));
            for run in runs {
                let end = std::panic::catch_unwind(|| run(&code)).expect_err("a result");
                assert_eq!(
                    end.downcast_ref::<String>(),
                    Some(&format!("code {}: {why}", code.hash()))
                );
            }
        }
    }
    #[test]
    fn exact_identity_and_scopes() {
        let raw: Bytes = empty().encode().into();
        let code = VerifiedCode::from_raw(raw.clone());
        assert_eq!(code.hash(), keccak256(&raw));
        assert_eq!(
            VerifiedCode::new(raw.clone(), B256::ZERO).unwrap_err(),
            VerifiedCodeError::HashMismatch
        );
        assert!(verified_code(code.hash()).is_none());
        with_verified_codes(core::slice::from_ref(&code), || {
            assert!(verified_code_for_raw(&raw).is_some());
            let separate_allocation = raw.to_vec();
            assert!(verified_code_for_raw(&separate_allocation).is_none());
            with_verified_codes(&[], || assert!(verified_code(code.hash()).is_none()));
            assert!(verified_code(code.hash()).is_some());
            let failed = std::panic::catch_unwind(|| with_verified_codes(&[], || panic!("scope")));
            assert!(failed.is_err());
            assert!(verified_code(code.hash()).is_some());
        });
        assert!(verified_code(code.hash()).is_none());
    }
    #[test]
    fn codes_come_and_go_within_their_scope() {
        let raw: Bytes = empty().encode().into();
        let code = VerifiedCode::from_raw(raw.clone());
        let known = KnownCode {
            length: raw.len(),
            kind: CodeKind::Wasm,
        };
        add_verified_code(&code);
        remember_code(code.hash(), known);
        assert!(verified_code(code.hash()).is_none(), "outside of a scope");
        assert_eq!(known_code(code.hash()), None, "outside of a scope");

        let of_the_scope = || (verified_code(code.hash()), verified_code_for_raw(&raw));
        with_verified_codes(&[], || {
            add_verified_code(&code);
            remember_code(code.hash(), known);
            assert!(matches!(of_the_scope(), (Some(_), Some(_))));
            with_verified_codes(&[], || {
                assert!(matches!(of_the_scope(), (None, None)));
                assert_eq!(known_code(code.hash()), None);
            });
            forget_verified_code(code.hash());
            assert!(matches!(of_the_scope(), (None, None)));
            assert_eq!(known_code(code.hash()), Some(known));
            assert_eq!(
                Arc::strong_count(&code.module),
                1,
                "the catalogue kept a handle"
            );
            forget_verified_code(code.hash());
            add_verified_code(&code);
            assert!(matches!(of_the_scope(), (Some(_), Some(_))));
        });
        assert_eq!(known_code(code.hash()), None);
    }
    /// Another code may come to lie where a handle that the catalogue does not hold has been.
    #[test]
    fn a_second_handle_of_a_code_leaves_nothing_in_the_catalogue() {
        let raw = empty().encode();
        let first = VerifiedCode::from_raw(raw.clone().into());
        with_verified_codes(core::slice::from_ref(&first), || {
            let second: Bytes = raw.into();
            add_verified_code(&VerifiedCode::from_raw(second.clone()));
            assert!(verified_code_for_raw(&second).is_none());
            assert!(verified_code_for_raw(first.raw()).is_some());
        });
    }
    #[test]
    fn a_code_of_any_length_has_a_handle() {
        let zeros = "\\00".repeat(RWASM_MAX_CODE_SIZE);
        let module = test_contract_module(&format!(
            r#"(module (memory {}) (data (i32.const 0) "{zeros}"))"#,
            RWASM_MAX_CODE_SIZE.div_ceil(65536)
        ));
        let raw = module.encode();
        assert!(raw.len() > RWASM_MAX_CODE_SIZE);
        let hash = keccak256(&raw);
        let code = VerifiedCode::new(raw.into(), hash).unwrap();
        assert_eq!(code.module(), Ok(&module));
    }
}
