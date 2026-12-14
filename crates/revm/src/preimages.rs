//! Journal-aware application code resolution for the opt-in root interruption scheduler.
use fluentbase_runtime::session::CodePreimages;
use revm::{
    context::JournalTr,
    primitives::{Bytes, B256},
    state::EvmState,
    Database,
};

/// Resolves current, uncommitted code before consulting the backing database/witness.
///
/// This borrows the journal only during lookup. Construct it again after each yield so the STF
/// can mutate or roll back the journal between invocations. It does not resolve account ownership,
/// EIP-7702 delegation or access permissions; account calls retain the existing REVM routing.
/// Immutable preimages may remain cached after a revert. The STF must obtain address-to-hash
/// mappings from the current journal whenever authorizing an account call.
pub struct JournalCodePreimages<'a, J> {
    journal: &'a mut J,
}

impl<'a, J> JournalCodePreimages<'a, J> {
    pub fn new(journal: &'a mut J) -> Self {
        Self { journal }
    }
}

impl<J> CodePreimages for JournalCodePreimages<'_, J>
where
    J: JournalTr<State = EvmState>,
{
    type Error = <J::Database as Database>::Error;

    fn code_by_hash(&mut self, hash: B256) -> Result<Option<Bytes>, Self::Error> {
        // A deployed/upgraded module need not exist in the backing DB yet. Select by canonical
        // address order if the same hash occurs more than once, independent of HashMap order.
        let current = self
            .journal
            .evm_state()
            .iter()
            .filter(|(_, account)| account.info.code_hash == hash && account.info.code.is_some())
            .min_by_key(|(address, _)| **address)
            .and_then(|(_, account)| account.info.code.as_ref())
            .map(|code| code.original_bytes());
        if current.is_some() {
            return Ok(current);
        }
        let code = self.journal.db_mut().code_by_hash(hash)?;
        if code.is_empty() {
            return Ok(None);
        }
        // The session verifies the canonical hash and bounded rWasm encoding before caching it.
        Ok(Some(code.original_bytes()))
    }
}

#[cfg(test)]
mod tests;
