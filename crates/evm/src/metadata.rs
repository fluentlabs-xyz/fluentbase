use crate::bytecode::{AnalyzedBytecode, LegacyBytecode};
use alloc::vec;
use fluentbase_sdk::{crypto::crypto_keccak256, Bytes, B256};

pub enum EthereumMetadata {
    Legacy(LegacyBytecode),
    Analyzed(AnalyzedBytecode),
}

pub const ETHEREUM_METADATA_VERSION_ANALYZED: B256 = B256::with_last_byte(0x01);

impl EthereumMetadata {
    pub fn new_analyzed(bytecode: Bytes) -> Self {
        let code_hash = crypto_keccak256(bytecode.as_ref());
        Self::Analyzed(AnalyzedBytecode::new(bytecode, code_hash))
    }

    pub fn new_legacy(bytecode: Bytes) -> Self {
        let hash = crypto_keccak256(bytecode.as_ref());
        Self::Legacy(LegacyBytecode { hash, bytecode })
    }

    pub fn read_from_bytes(metadata: &Bytes) -> Option<Self> {
        if metadata.len() < 32 {
            return None;
        }
        Some(match B256::from_slice(&metadata[0..32]) {
            ETHEREUM_METADATA_VERSION_ANALYZED => {
                #[cfg(target_arch = "wasm32")]
                let stored = &metadata[32..];
                #[cfg(not(target_arch = "wasm32"))]
                let stored = &metadata.slice(32..);
                Self::Analyzed(AnalyzedBytecode::deserialize(stored).ok()?)
            }
            hash => {
                let bytecode = metadata.slice(32..);
                Self::Legacy(LegacyBytecode { hash, bytecode })
            }
        })
    }

    /// The hash and the original code of a contract, from either stored form. It accepts what
    /// [`Self::read_from_bytes`] accepts, without decoding the jump table or copying the code.
    ///
    /// DANGER: a contract sees the result as `EXTCODESIZE`, `EXTCODEHASH` and `EXTCODECOPY`, so it
    /// has to be the one that a node gives, for damaged forms too. All lengths are read from the
    /// state: each is checked against the bytes that are there before it is used.
    pub fn read_code(metadata: &Bytes) -> Option<LegacyBytecode> {
        let (version, stored) = metadata.split_first_chunk::<32>()?;
        if *version != ETHEREUM_METADATA_VERSION_ANALYZED {
            return Some(LegacyBytecode {
                hash: B256::from(*version),
                bytecode: metadata.slice(32..),
            });
        }
        // The fields of `AnalyzedBytecode::serialize`.
        let (hash, stored) = stored.split_first_chunk::<32>()?;
        let (len, stored) = stored.split_first_chunk::<8>()?;
        let (padded, stored) = split_vector(stored)?;
        split_vector(stored)?; // the jump table
        let code = padded.get(..usize::try_from(u64::from_le_bytes(*len)).ok()?)?;
        Some(LegacyBytecode {
            hash: B256::from(*hash),
            bytecode: metadata.slice_ref(code),
        })
    }

    pub fn write_to_bytes(&self) -> Bytes {
        match self {
            EthereumMetadata::Legacy(legacy_bytecode) => {
                let mut result = vec![];
                result.extend_from_slice(&legacy_bytecode.hash[..]);
                result.extend_from_slice(&legacy_bytecode.bytecode[..]);
                result.into()
            }
            EthereumMetadata::Analyzed(analyzed_bytecode) => {
                let hint_size = analyzed_bytecode.hint_size();
                let mut result = vec![0u8; B256::len_bytes() + hint_size];
                result[0..B256::len_bytes()]
                    .copy_from_slice(&ETHEREUM_METADATA_VERSION_ANALYZED[..]);
                analyzed_bytecode
                    .serialize(&mut result[B256::len_bytes()..])
                    .unwrap_or_else(|_| unreachable!("evm: failed to serialize analyzed bytecode"));
                result.into()
            }
        }
    }

    pub fn code_size(&self) -> usize {
        match self {
            EthereumMetadata::Legacy(bytecode) => bytecode.bytecode.len(),
            EthereumMetadata::Analyzed(bytecode) => bytecode.len(),
        }
    }

    pub fn code_hash(&self) -> B256 {
        match self {
            EthereumMetadata::Legacy(bytecode) => bytecode.hash,
            EthereumMetadata::Analyzed(bytecode) => bytecode.hash(),
        }
    }

    pub fn code_copy(&self) -> Bytes {
        match self {
            EthereumMetadata::Legacy(bytecode) => bytecode.bytecode.clone(),
            EthereumMetadata::Analyzed(bytecode) => bytecode.original_bytes(),
        }
    }
}

/// Splits a vector, stored as its length and its bytes, from what follows it.
fn split_vector(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = bytes.split_first_chunk::<8>()?;
    rest.split_at_checked(usize::try_from(u64::from_le_bytes(*len)).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the decoder of the whole stored form says of the code.
    fn decoded(metadata: &Bytes) -> Option<(B256, usize, Bytes)> {
        let metadata = EthereumMetadata::read_from_bytes(metadata)?;
        Some((
            metadata.code_hash(),
            metadata.code_size(),
            metadata.code_copy(),
        ))
    }

    /// Whether the decoder of the whole stored form can be asked at all: it allocates what the
    /// length of a vector says before it looks for the bytes, and a false one can end the process.
    fn is_decodable(metadata: &Bytes) -> bool {
        let length = |at: usize| {
            let bytes = metadata.get(at..at + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().unwrap()) as usize)
        };
        let is_sane = |length: usize| length < 1 << 28;
        !metadata.starts_with(&ETHEREUM_METADATA_VERSION_ANALYZED[..])
            || length(72)
                .is_none_or(|padded| is_sane(padded) && length(80 + padded).is_none_or(is_sane))
    }

    fn assert_same_code(metadata: &Bytes) -> bool {
        let read = EthereumMetadata::read_code(metadata)
            .map(|code| (code.hash, code.bytecode.len(), code.bytecode));
        if !is_decodable(metadata) {
            assert_eq!(read, None, "{metadata}");
            return false;
        }
        assert_eq!(read, decoded(metadata), "{metadata}");
        read.is_some()
    }

    #[test]
    fn code_read_in_place_is_the_decoded_one() {
        let codes = [
            Bytes::new(),
            Bytes::from_static(&[0x60, 0x00, 0x5b]),
            Bytes::from([0x5b; 33]),
            Bytes::from_static(&[0x7f]),
        ];
        for code in codes {
            let legacy = EthereumMetadata::new_legacy(code.clone()).write_to_bytes();
            let analyzed = EthereumMetadata::new_analyzed(code).write_to_bytes();
            for stored in [&legacy, &analyzed] {
                assert!(assert_same_code(stored));
                for len in 0..stored.len() {
                    assert_same_code(&stored.slice(..len));
                }
                // bytes behind the last field
                assert!(assert_same_code(&[&stored[..], &[7; 9]].concat().into()));
            }

            let padded = u64::from_le_bytes(analyzed[72..80].try_into().unwrap()) as usize;
            // the lengths: of the code, of the padded code, of the jump table
            for place in [64, 72, 80 + padded] {
                let mut refused = 0;
                for len in (0..=analyzed.len() as u64 + 1).chain([1 << 20]) {
                    let mut damaged = analyzed.to_vec();
                    damaged[place..place + 8].copy_from_slice(&len.to_le_bytes());
                    refused += usize::from(!assert_same_code(&damaged.into()));
                }
                assert!(refused > 0, "the length at {place} is not checked");
            }
        }
    }

    #[test]
    fn lengths_that_overflow_are_refused() {
        let stored = EthereumMetadata::new_analyzed(Bytes::from_static(&[0x00])).write_to_bytes();
        let padded = u64::from_le_bytes(stored[72..80].try_into().unwrap()) as usize;
        for place in [64, 72, 80 + padded] {
            for len in [u64::MAX, u64::MAX - 80, 1 << 63, 1 << 32] {
                let mut damaged = stored.to_vec();
                damaged[place..place + 8].copy_from_slice(&len.to_le_bytes());
                assert!(EthereumMetadata::read_code(&damaged.into()).is_none());
            }
        }
    }

    #[test]
    fn rejects_truncated_analyzed_metadata() {
        let metadata = EthereumMetadata::new_analyzed(Bytes::from_static(&[0x60, 0x00, 0x5b]))
            .write_to_bytes();
        for len in 0..metadata.len() {
            assert!(
                EthereumMetadata::read_from_bytes(&metadata.slice(..len)).is_none(),
                "accepted metadata truncated to {len} bytes"
            );
        }
    }

    #[test]
    fn rejects_analyzed_metadata_with_invalid_code_length() {
        let mut metadata = EthereumMetadata::new_analyzed(Bytes::from_static(&[0x00]))
            .write_to_bytes()
            .to_vec();
        // The original code length follows the version and code hash.
        metadata[64..72].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(EthereumMetadata::read_from_bytes(&metadata.into()).is_none());
    }

    #[test]
    fn analyzed_code_is_read_without_a_copy() {
        let metadata = EthereumMetadata::new_analyzed(Bytes::from_static(&[0x60, 0x00, 0x5b]));
        let metadata = metadata.write_to_bytes();
        let Some(EthereumMetadata::Analyzed(code)) = EthereumMetadata::read_from_bytes(&metadata)
        else {
            panic!("the metadata was written analyzed");
        };
        // behind the version, the hash, the length and the length of the padded code
        assert_eq!(
            code.as_slice().as_ptr_range(),
            metadata[80..83].as_ptr_range()
        );
    }

    #[test]
    fn valid_metadata_preserves_code_queries() {
        for code in [Bytes::new(), Bytes::from_static(&[0x60, 0x00, 0x5b])] {
            for metadata in [
                EthereumMetadata::new_legacy(code.clone()),
                EthereumMetadata::new_analyzed(code.clone()),
            ] {
                let decoded =
                    EthereumMetadata::read_from_bytes(&metadata.write_to_bytes()).unwrap();
                assert_eq!(decoded.code_size(), code.len());
                assert_eq!(decoded.code_copy(), code);
                assert_eq!(decoded.code_hash(), crypto_keccak256(&code));
            }
        }
    }
}
