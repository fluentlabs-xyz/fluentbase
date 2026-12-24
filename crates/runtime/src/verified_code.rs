//! Immutable code identity for already-admitted rWasm. Encoding checks are not Wasm admission.
use fluentbase_types::{bincode, keccak256, Bytes, B256, RWASM_MAX_CODE_SIZE};
use rwasm::{RwasmModule, RwasmModuleInner};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

type Decoded = Result<RwasmModule, VerifiedCodeError>;

#[derive(Clone, Debug)]
pub struct VerifiedCode {
    raw: Bytes,
    hash: B256,
    /// What the raw bytes decode to, for this handle and all its clones, once one has asked.
    module: Arc<OnceLock<Decoded>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedCodeError {
    TooLarge,
    HashMismatch,
    MalformedCode,
}
impl core::fmt::Display for VerifiedCodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "verified code: {self:?}")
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
        let code = Self::from_raw(raw)?;
        if code.hash != expected {
            return Err(VerifiedCodeError::HashMismatch);
        }
        Ok(code)
    }
    pub fn from_raw(raw: Bytes) -> Result<Self, VerifiedCodeError> {
        if raw.len() > RWASM_MAX_CODE_SIZE {
            return Err(VerifiedCodeError::TooLarge);
        }
        Ok(Self {
            hash: keccak256(&raw),
            raw,
            module: Arc::default(),
        })
    }
    pub fn raw(&self) -> &Bytes {
        &self.raw
    }
    /// The module of the code, decoded by the first call, with a bound on what it may allocate.
    /// Bytes behind the module are ignored, as a node ignores them.
    ///
    /// # Errors
    ///
    /// When the bytes do not begin with a module. A node cannot run such code, so whoever wanted
    /// to run it must end the run and not make a result of the error.
    pub fn module(&self) -> Result<&RwasmModule, VerifiedCodeError> {
        let decode = || {
            let limit = bincode::config::legacy().with_limit::<{ RWASM_MAX_CODE_SIZE * 16 }>();
            let decoded = bincode::decode_from_slice::<RwasmModuleInner, _>(&self.raw, limit);
            decoded
                .map(|(module, _)| module.into())
                .map_err(|_| VerifiedCodeError::MalformedCode)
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
#[derive(Default)]
struct Catalogue {
    hashes: BTreeMap<B256, VerifiedCode>,
    // Identity of immutable shared Bytes allocations, never serialized or used for consensus.
    // A miss falls back to hashing the actual bytes. No unverified hash can enter this index.
    allocations: BTreeMap<(usize, usize), B256>,
}
thread_local! { static CODES: RefCell<Option<Arc<Catalogue>>> = const { RefCell::new(None) }; }
/// Install authenticated code for one root execution. Nested scopes and unwind restore the
/// previous catalogue. Address-to-code routing must continue to consult current journal state.
pub fn with_verified_codes<T>(codes: &[VerifiedCode], run: impl FnOnce() -> T) -> T {
    let mut catalogue = Catalogue::default();
    for code in codes {
        catalogue
            .allocations
            .insert((code.raw.as_ptr() as usize, code.raw.len()), code.hash);
        catalogue
            .hashes
            .entry(code.hash)
            .or_insert_with(|| code.clone());
    }
    struct Restore(Option<Arc<Catalogue>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CODES.with(|codes| *codes.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CODES.with(|codes| codes.borrow_mut().replace(Arc::new(catalogue))));
    run()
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
        let hash = codes.allocations.get(&(raw.as_ptr() as usize, raw.len()))?;
        codes.hashes.get(hash).cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_executor_defaults_match_verified_execution() {
        use crate::{RuntimeContext, RuntimeExecutor};
        use fluentbase_types::{Address, BytecodeOrHash, STATE_MAIN};
        let wasm = wat::parse_str("(module (func (export \"main\")))").unwrap();
        let (module, _) = RwasmModule::compile(
            rwasm::CompilationConfig::default().with_entrypoint_name("main".into()),
            &wasm,
        )
        .unwrap();
        let code = VerifiedCode::from_raw(module.serialize().into()).unwrap();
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
        let module = RwasmModule::empty();
        let raw = module.serialize();
        let code = VerifiedCode::from_raw(raw.clone().into()).unwrap();
        assert!(
            code.module.get().is_none(),
            "decoded before it was asked for"
        );
        let clone = code.clone();
        assert_eq!(clone.module(), Ok(&module));
        assert_eq!(code.module.get(), Some(&Ok(module.clone())));

        let trailing: Bytes = [&raw[..], &[0]].concat().into();
        let hash = keccak256(&trailing);
        let trailing = VerifiedCode::new(trailing, hash).unwrap();
        assert_eq!(trailing.module(), Ok(&module));

        // Hostile section lengths are rejected before allocating their requested extent.
        let mut hostile = raw.clone();
        hostile[3..11].copy_from_slice(&u64::MAX.to_le_bytes());
        for bytes in [b"bad".to_vec(), raw[..raw.len() - 1].to_vec(), hostile] {
            let code = VerifiedCode::from_raw(bytes.into()).unwrap();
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
        let code = VerifiedCode::from_raw(Bytes::from_static(b"bad")).unwrap();
        for run in runs {
            let end = std::panic::catch_unwind(|| run(&code)).expect_err("a result");
            assert_eq!(
                end.downcast_ref::<String>(),
                Some(&format!(
                    "code {}: verified code: MalformedCode",
                    code.hash()
                ))
            );
        }
    }
    #[test]
    fn exact_identity_and_scopes() {
        let raw: Bytes = RwasmModule::empty().serialize().into();
        let code = VerifiedCode::from_raw(raw.clone()).unwrap();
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
}
