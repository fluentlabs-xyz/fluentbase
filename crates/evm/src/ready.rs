//! Codes that a frame runs as they are, and a store that keeps them from one frame to the next. The
//! Wasm is deployed and has neither: it makes the code ready for each frame.
use crate::bytecode::AnalyzedBytecode;
use fluentbase_sdk::{Bytes, HashMap, B256};
use revm_bytecode::Bytecode;

/// A code behind which this program has written the zeros that end it, with its jump table and its
/// hash. Clones share them, and nobody can change them.
#[derive(Clone, Debug)]
pub struct ReadyCode {
    bytecode: Bytecode,
    hash: B256,
}

impl From<AnalyzedBytecode> for ReadyCode {
    fn from(analyzed: AnalyzedBytecode) -> Self {
        let hash = analyzed.hash();
        let bytecode = analyzed.into_bytecode();
        Self { bytecode, hash }
    }
}

impl ReadyCode {
    /// Hash of the original bytecode.
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    pub(crate) fn into_bytecode(self) -> Bytecode {
        self.bytecode
    }
}

/// Ready codes by the metadata that each was made of, each from its first frame on.
///
/// A code is found by where its metadata lies, not by the hash that the metadata states of itself and
/// that nobody here has checked. Equal metadata at another place has a code of its own.
#[derive(Debug, Default)]
pub struct ReadyCodes {
    /// By place and length.
    codes: HashMap<(usize, usize), Kept>,
    /// What the codes count for, at most [`Self::MOST_BYTES`].
    bytes: usize,
}

#[derive(Debug)]
struct Kept {
    /// SECURITY: as long as it is held, its bytes stay as they are and no others come to lie at its
    /// place. Without it a frame could run the code of another account.
    _metadata: Bytes,
    code: ReadyCode,
}

impl ReadyCodes {
    /// How much is kept: the longest code of a contract 150 times, each with its metadata.
    pub const MOST_BYTES: usize = 8 << 20;
    /// What a code counts for beside its own bytes, so that many short ones have a bound too.
    const BESIDE: usize = 256;

    /// The code of `metadata`: the one that is kept, or what `make` gives, which is kept from then on.
    ///
    /// What would pass [`Self::MOST_BYTES`] takes the place of all that was there, and a code that does
    /// so alone is not kept. A frame that runs a code goes on with it either way.
    pub fn of(
        &mut self,
        metadata: &Bytes,
        make: impl FnOnce() -> Option<ReadyCode>,
    ) -> Option<ReadyCode> {
        let place = (metadata.as_ptr().addr(), metadata.len());
        if let Some(kept) = self.codes.get(&place) {
            return Some(kept.code.clone());
        }
        let code = make()?;
        let padded = code.bytecode.bytes_ref().len();
        let bytes = metadata.len() + padded + padded.div_ceil(8) + Self::BESIDE;
        if bytes <= Self::MOST_BYTES {
            if self.bytes + bytes > Self::MOST_BYTES {
                *self = Self::default();
            }
            self.bytes += bytes;
            let kept = Kept {
                _metadata: metadata.clone(),
                code: code.clone(),
            };
            self.codes.insert(place, kept);
        }
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bytecode::tests::{blob, canonical, run, Random},
        metadata::ETHEREUM_METADATA_VERSION_ANALYZED,
        EthereumMetadata,
    };
    use revm_primitives::hardfork::SpecId;

    fn made(metadata: &Bytes) -> Option<ReadyCode> {
        Some(match EthereumMetadata::read_from_bytes(metadata)? {
            EthereumMetadata::Analyzed(code) => code.into(),
            EthereumMetadata::Legacy(code) => {
                AnalyzedBytecode::new(code.bytecode, code.hash).into()
            }
        })
    }

    /// The code of the next frame that runs this metadata.
    fn of(codes: &mut ReadyCodes, metadata: &Bytes) -> ReadyCode {
        codes.of(metadata, || made(metadata)).unwrap()
    }

    fn kept(codes: &mut ReadyCodes, metadata: &Bytes) -> ReadyCode {
        let code = codes.of(metadata, || panic!("the code was not kept"));
        code.expect("a code is kept")
    }

    fn legacy(code: &[u8]) -> Bytes {
        EthereumMetadata::new_legacy(Bytes::copy_from_slice(code)).write_to_bytes()
    }

    /// Analyzed metadata with every field as given.
    fn analyzed(code: &[u8], padding: &[u8], table: &[u8]) -> Bytes {
        let padded = [code, padding].concat();
        let fields = blob(B256::repeat_byte(7), code.len() as u64, &padded, table);
        [&ETHEREUM_METADATA_VERSION_ANALYZED[..], &fields]
            .concat()
            .into()
    }

    /// Whatever is stored behind a code, each frame has the code of its metadata, fresh zeros behind it,
    /// and its length, its jump table and its hash.
    #[test]
    fn a_kept_code_is_the_one_of_its_metadata() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let mut all: Vec<_> = (0..300).map(|len| random.code(len % 90)).collect();
        // code that ends in the middle of a push, after none, some and all but one of its data
        for push in 0x60..=0x7fu8 {
            for data in [0, (push as usize - 0x60) / 2, push as usize - 0x60] {
                all.push([vec![0x5b, push], vec![0x5b; data]].concat());
            }
        }
        let mut codes = ReadyCodes::default();
        for code in all {
            let (padded, table) = canonical(&code);
            let of_revm = padded[code.len()..].to_vec();
            let mut metadata = vec![legacy(&code)];
            for padding in [of_revm, vec![], vec![0x5b; 1], vec![0xfe; 40]] {
                metadata.push(analyzed(&code, &padding, &table));
                metadata.push(analyzed(&code, &padding, &[&table[..], &[0xff]].concat()));
            }
            for metadata in &metadata {
                let alone = made(metadata).unwrap();
                for ready in [of(&mut codes, metadata), kept(&mut codes, metadata)] {
                    let bytecode = &ready.bytecode;
                    assert_eq!(bytecode.original_byte_slice(), code);
                    assert_eq!(bytecode.bytes_ref()[code.len()..], [0; 33]);
                    assert_eq!(bytecode.legacy_jump_table().unwrap().as_slice(), table);
                    assert_eq!((ready.hash, bytecode), (alone.hash, &alone.bytecode));
                    let canonical = AnalyzedBytecode::new(code.clone().into(), B256::ZERO);
                    assert_eq!(
                        run(ready.clone(), SpecId::OSAKA),
                        run(canonical, SpecId::OSAKA)
                    );
                }
            }
        }
    }

    #[test]
    fn metadata_that_begins_at_the_same_place_has_its_own_code() {
        let mut codes = ReadyCodes::default();
        let metadata = legacy(&[0x5b; 40]);
        for len in (32..=metadata.len()).rev() {
            let metadata = metadata.slice(..len);
            let all = [of(&mut codes, &metadata), kept(&mut codes, &metadata)];
            assert_eq!(all.map(|code| code.bytecode.len()), [len - 32; 2]);
        }
    }

    /// The allocator gives the place of what is dropped to the next of its length.
    #[test]
    fn a_code_does_not_outlive_its_metadata() {
        let mut codes = ReadyCodes::default();
        for byte in 0..200 {
            let code = [byte; 600];
            let metadata = legacy(&code);
            let ready = of(&mut codes, &metadata);
            assert_eq!(ready.bytecode.original_byte_slice(), code);
        }
    }

    #[test]
    fn metadata_without_a_code_has_none_each_time() {
        let mut codes = ReadyCodes::default();
        let metadata = analyzed(&[0x5b], &[], &[1]).slice(..40);
        for _ in 0..2 {
            assert!(codes.of(&metadata, || made(&metadata)).is_none());
        }
        assert!(metadata.is_unique(), "something is kept");
    }

    /// What is kept has a bound, for long codes and for many short ones, and the code that runs is there
    /// either way.
    #[test]
    fn what_is_kept_has_a_bound() {
        let mut codes = ReadyCodes::default();
        for (len, many) in [(24_576, 400), (1, 40_000)] {
            let all: Vec<_> = (0..many).map(|_| legacy(&vec![0x5b; len])).collect();
            for metadata in &all {
                assert_eq!(of(&mut codes, metadata).bytecode.len(), len);
            }
            let held = all.iter().filter(|metadata| !metadata.is_unique()).count();
            // the metadata, and the code with its zeros and its table, each with a word for the allocator
            let bytes = held * (2 * len + len / 8 + 100);
            assert!(
                bytes <= ReadyCodes::MOST_BYTES,
                "{held} codes of {len} bytes"
            );
            assert!((1..many).contains(&held), "{held} codes of {len} bytes");
            kept(&mut codes, all.last().unwrap());
            assert!(all[0].is_unique(), "the first is there with the last");
        }

        let small = legacy(&[0x5b]);
        of(&mut codes, &small);
        let large = legacy(&vec![0x5b; ReadyCodes::MOST_BYTES / 2]);
        let code = of(&mut codes, &large);
        assert_eq!(code.bytecode.len(), ReadyCodes::MOST_BYTES / 2);
        assert!(large.is_unique(), "a code above the bound is kept");
        kept(&mut codes, &small);
    }
}
