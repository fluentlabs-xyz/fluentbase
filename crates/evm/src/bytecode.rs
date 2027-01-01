//! Compact representation of analyzed EVM bytecode.
//!
//! Stores padded bytecode, original length, jump table, and code hash for
//! fast interpreter setup and inexpensive serialization.
use alloc::vec::Vec;
use bincode::{borrow_decode_from_slice, enc::write::SliceWriter, encode_into_writer, error};
use fluentbase_sdk::{Bytes, B256};
use revm_bytecode::{Bytecode, JumpTable};

/// Zero bytes that follow the code when it runs, whatever padding is stored with it.
///
/// A jump lands below the code's length, and the longest instruction, `PUSH32` as the last byte,
/// continues 33 bytes further, at a zero: STOP.
pub(crate) const PADDING: usize = 33;

/// A legacy bytecode
#[derive(Debug)]
pub struct LegacyBytecode {
    pub hash: B256,
    pub bytecode: Bytes,
}

#[derive(Debug)]
/// Bytecode plus metadata required by the interpreter.
pub struct AnalyzedBytecode {
    /// A padded bytecode as it is stored (length might be different). Its padding is only kept to
    /// be written back unchanged: it is part of what the account's code hash covers.
    bytecode: Bytes,
    /// An original bytecode len (w/o padding)
    len: u64,
    /// Jump table for JUMPDEST checks
    jump_table: JumpTable,
    /// Code hash of bytecode (non-padded version)
    hash: B256,
}

impl Default for AnalyzedBytecode {
    fn default() -> Self {
        Self::new(Bytes::default(), B256::ZERO)
    }
}

impl AnalyzedBytecode {
    /// Analyze legacy bytecode, preserving its original length and hash.
    pub fn new(bytecode: Bytes, hash: B256) -> Self {
        let len = bytecode.len() as u64;
        // The public constructor handles empty code with a padded STOP. Calling
        // analyze_legacy directly leaves it empty, which new_analyzed rejects.
        let analyzed = Bytecode::new_legacy(bytecode);
        Self {
            bytecode: analyzed.bytecode().clone(),
            len,
            jump_table: analyzed.legacy_jump_table().unwrap().clone(),
            hash,
        }
    }

    pub fn hint_size(&self) -> usize {
        8 // padded bytecode len
        + self.bytecode.len() // padded bytecode
        + 8 // original bytecode len
        + 8 // jump table len
        + self.jump_table.as_slice().len() // jump table
        + 32 // code hash
    }

    /// Serialize into a contiguous buffer suitable for metadata storage.
    pub fn serialize(&self, buffer: &mut [u8]) -> Result<(), error::EncodeError> {
        debug_assert!(buffer.len() >= self.hint_size());
        let mut writer = SliceWriter::new(buffer);
        let config = bincode::config::legacy();
        encode_into_writer(self.hash.0, &mut writer, config)?;
        encode_into_writer(self.len, &mut writer, config)?;
        encode_into_writer(&self.bytecode[..], &mut writer, config)?;
        encode_into_writer(self.jump_table.as_slice(), &mut writer, config)?;
        Ok(())
    }

    /// Deserialize from a buffer produced by `serialize`.
    ///
    /// A jump table of the right size is taken as it is; of any other size, the code is analyzed
    /// again.
    pub fn deserialize(bytes: &Stored) -> Result<Self, error::DecodeError> {
        // Borrowed, so that a length no input can hold is an error and not an allocation.
        type Fields<'a> = ([u8; 32], u64, &'a [u8], &'a [u8]);
        let ((hash, len, bytecode, jump_table), _): (Fields<'_>, usize) =
            borrow_decode_from_slice(bytes, bincode::config::legacy())?;
        let hash = B256::from(hash);
        let code_len = usize::try_from(len)
            .ok()
            .filter(|code_len| *code_len <= bytecode.len())
            .ok_or(error::DecodeError::ArrayLengthMismatch {
                required: len as usize,
                found: bytecode.len(),
            })?;
        if jump_table.len() != code_len.div_ceil(8) {
            return Ok(Self::new(
                Bytes::copy_from_slice(&bytecode[..code_len]),
                hash,
            ));
        }
        // SECURITY: that a mark is a JUMPDEST, and no mark none, is taken here from the stored
        // table, unchecked. A false mark would run push data as code, in `by_hand` as in `step`;
        // a missing one would fail a valid jump. This rests on:
        // - the account's code hash covers the whole blob, table included, so neither a caller
        //   nor a prover can offer another table for an account;
        // - only this crate's canonical analysis writes the blob: at contract creation, in the
        //   genesis build and in the host's upgrade of an EVM contract. Whoever may replace the
        //   EVM runtime could write a false one, but could as well run any code.
        // So the rule for what marks a JUMPDEST may never change under
        // `ETHEREUM_METADATA_VERSION_ANALYZED`: tables written before the change would keep the
        // old rule for good. Another rule needs another version byte, known to all nodes first.
        // Memory safety does not rest on this, see `into_bytecode`.
        Ok(Self {
            #[cfg(target_arch = "wasm32")]
            bytecode: Bytes::copy_from_slice(bytecode),
            #[cfg(not(target_arch = "wasm32"))]
            bytecode: bytes.slice_ref(bytecode),
            len,
            jump_table: JumpTable::from_slice(jump_table, code_len),
            hash,
        })
    }

    /// Restore executable bytecode, followed by fresh padding.
    pub(crate) fn into_bytecode(self) -> Bytecode {
        let len = self.len();
        let mut padded = Vec::with_capacity(len + PADDING);
        padded.extend_from_slice(self.as_slice());
        padded.resize(len + PADDING, 0);
        // SAFETY: `new_analyzed` needs padding that no instruction reads past. A jump is valid
        // only below the bit length of the table, which both constructors make equal to `len`,
        // so the program counter passes `len` only by running off the last instruction. That
        // instruction starts below `len` and reads at most 32 bytes, and the zero after them is
        // a STOP: nothing past `len + PADDING` is read, whatever the table marks.
        unsafe { Bytecode::new_analyzed(padded.into(), len, self.jump_table) }
    }

    /// Hash of the original bytecode.
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    /// Return a shared view of the original bytecode bytes.
    pub fn original_bytes(&self) -> Bytes {
        self.bytecode.slice(..self.len())
    }

    /// Return the original (unpadded) bytecode slice.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytecode[..self.len as usize]
    }

    /// Original bytecode length (before padding).
    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// What [`AnalyzedBytecode::deserialize`] reads. A native build leaves the code a part of it, so that
/// the code is copied once, where `into_bytecode` puts the padding behind it. The Wasm is deployed and
/// has to keep its bytes, so it copies twice.
#[cfg(not(target_arch = "wasm32"))]
pub type Stored = Bytes;
#[cfg(target_arch = "wasm32")]
pub type Stored = [u8];

#[cfg(test)]
pub(crate) mod tests {
    use crate::{bytecode::AnalyzedBytecode, ready::ReadyCode, types::InterruptingInterpreter};
    use bincode::error::DecodeError;
    use fluentbase_sdk::{hex, Bytes, SharedContextInputV1, B256};
    use revm_bytecode::Bytecode;
    use revm_interpreter::{
        host::DummyHost,
        instructions::{gas_table, instruction_table},
        interpreter_types::{Jumps, LoopControl},
        Gas,
    };
    use revm_primitives::hardfork::SpecId;

    #[test]
    fn empty_bytecode_can_initialize_the_interpreter() {
        let analyzed = AnalyzedBytecode::new(Bytes::new(), B256::ZERO);
        let vm = crate::evm::EthVM::new(
            SharedContextInputV1::default(),
            Bytes::new(),
            analyzed.into(),
        );
        assert!(vm.interpreter.bytecode.original_byte_slice().is_empty());
    }

    #[test]
    fn historical_unpadded_empty_metadata_can_initialize_the_interpreter() {
        let analyzed = AnalyzedBytecode::default();
        let mut encoded = vec![0; analyzed.hint_size()];
        analyzed.serialize(&mut encoded).unwrap();
        // Legacy wire format can encode empty original code and empty padding.
        // Keep the hash and original length, then encode empty bytecode/jump table.
        encoded.truncate(40);
        encoded.extend_from_slice(&0u64.to_le_bytes());
        encoded.extend_from_slice(&0u64.to_le_bytes());
        let analyzed = deserialized(&encoded).unwrap();
        let vm = crate::evm::EthVM::new(
            SharedContextInputV1::default(),
            Bytes::new(),
            analyzed.into(),
        );
        assert!(vm.interpreter.bytecode.original_byte_slice().is_empty());
    }

    /// The stored form, with every field as given.
    pub(crate) fn blob(hash: B256, len: u64, padded: &[u8], table: &[u8]) -> Vec<u8> {
        let mut blob = hash.to_vec();
        blob.extend(len.to_le_bytes());
        blob.extend((padded.len() as u64).to_le_bytes());
        blob.extend(padded);
        blob.extend((table.len() as u64).to_le_bytes());
        blob.extend(table);
        blob
    }

    pub(crate) fn canonical(code: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let analyzed = Bytecode::new_legacy(Bytes::copy_from_slice(code));
        let table = analyzed.legacy_jump_table().unwrap().as_slice().to_vec();
        (analyzed.bytecode().to_vec(), table)
    }

    fn deserialized(stored: &[u8]) -> Result<AnalyzedBytecode, DecodeError> {
        AnalyzedBytecode::deserialize(&Bytes::copy_from_slice(stored))
    }

    fn serialized(analyzed: &AnalyzedBytecode) -> Vec<u8> {
        let mut encoded = vec![0; analyzed.hint_size()];
        analyzed.serialize(&mut encoded).unwrap();
        encoded
    }

    /// Runs the code instruction by instruction and checks that each one lies, with its
    /// immediate, inside the code and its padding. Returns (pc, opcode, gas, stack) of each step
    /// and how the run ended.
    pub(crate) fn run(
        code: impl Into<ReadyCode>,
        spec: SpecId,
    ) -> (Vec<(usize, u8, u64, usize)>, String) {
        let mut vm =
            crate::evm::EthVM::new(SharedContextInputV1::default(), Bytes::new(), code.into());
        vm.interpreter.runtime_flag.spec_id = spec;
        vm.interpreter.gas = Gas::new(3000);
        let end = vm.interpreter.bytecode.bytecode().len();
        let instructions = instruction_table::<InterruptingInterpreter, DummyHost>();
        let gas = gas_table();
        let mut host = DummyHost::new(spec);
        let mut steps = vec![];
        loop {
            let pc = vm.interpreter.bytecode.pc();
            assert!(pc < end, "opcode at {pc} is outside of {end} bytes");
            let opcode = vm.interpreter.bytecode.opcode();
            let immediate = match opcode {
                0x60..=0x7f => opcode as usize - 0x5f,
                0xe6..=0xe8 => 1,
                _ => 0,
            };
            assert!(
                pc + immediate < end,
                "{opcode:#04x} at {pc} reads outside of {end} bytes"
            );
            if opcode == 0x44 {
                return (steps, "PREVRANDAO, which the dummy host lacks".into());
            }
            steps.push((
                pc,
                opcode,
                vm.interpreter.gas.remaining(),
                vm.interpreter.stack.len(),
            ));
            if let Err(error) = vm.interpreter.step(&instructions, &gas, &mut host) {
                return (
                    steps,
                    format!("{error:?} {:?}", vm.interpreter.bytecode.action()),
                );
            }
        }
    }

    /// Xorshift: the same codes on every run.
    pub(crate) struct Random(pub(crate) u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, end: usize) -> usize {
            (self.next() % end as u64) as usize
        }

        /// Code that jumps a lot, into push data and past its end too.
        pub(crate) fn code(&mut self, len: usize) -> Vec<u8> {
            let mut code = vec![];
            while code.len() < len {
                match self.below(8) {
                    0 | 1 => code.push(0x5b),
                    2 => {
                        let data = self.below(32);
                        code.push(0x60 + data as u8);
                        code.extend((0..self.below(data + 2)).map(|i| [0x5b, 0x60, 0][i % 3]));
                    }
                    3 | 4 => {
                        code.extend([0x5f, 0x61]);
                        code.extend((self.below(len + 40) as u16).to_be_bytes());
                        code.push([0x56, 0x57][self.below(2)]);
                    }
                    5 => code.push(0xe6 + self.below(3) as u8),
                    6 => code.push([0x5f, 0x80, 0x58, 0x38, 0x01, 0x50, 0x90, 0x00][self.below(8)]),
                    _ => code.push(self.next() as u8),
                }
            }
            code.truncate(len);
            code
        }
    }

    #[test]
    fn honest_blobs_run_as_canonical_analysis_does() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let mut codes = vec![vec![], vec![0x5b; 24_576], vec![0; 24_576]];
        codes.extend((0..=u8::MAX).map(|byte| vec![byte]));
        codes.extend([24_575, 24_576].map(|len| random.code(len)));
        // code that ends inside a PUSH, after none, some and all but one of its data
        for push in 0x60..=0x7fu8 {
            for data in [0, (push as usize - 0x60) / 2, push as usize - 0x60] {
                codes.push([vec![0x5b, push], vec![0x5b; data]].concat());
            }
        }
        for _ in 0..5_000 {
            let len = random.below(90);
            codes.push(random.code(len));
        }
        let hash = B256::repeat_byte(7);
        for code in codes {
            let (padded, table) = canonical(&code);
            let mut paddings = vec![padded.clone()];
            // revm 8 wrote no byte for the immediate of a final DUPN, SWAPN or EXCHANGE
            if code.last().is_some_and(|last| (0xe6..=0xe8).contains(last)) {
                paddings.push(padded[..padded.len() - 1].to_vec());
            }
            // and empty code was once stored without a STOP
            if code.is_empty() {
                paddings.push(vec![]);
            }
            for padded in paddings {
                let stored = blob(hash, code.len() as u64, &padded, &table);
                let load = || deserialized(&stored).unwrap();
                assert_eq!(serialized(&load()), stored, "{code:02x?}");
                assert_eq!((load().as_slice(), load().hash()), (&code[..], hash));
                let loaded = load().into_bytecode();
                assert_eq!(loaded.legacy_jump_table().unwrap().as_slice(), &table[..]);
                assert_eq!(loaded.original_byte_slice(), &code[..]);
                for spec in [SpecId::OSAKA, SpecId::AMSTERDAM] {
                    let analyzed = AnalyzedBytecode::new(code.clone().into(), hash);
                    assert_eq!(run(load(), spec), run(analyzed, spec), "{code:02x?}");
                }
            }
        }
    }

    #[test]
    fn forged_blobs_stay_in_the_code_and_its_padding() {
        let mut random = Random(0x1234_5678_9abc_def1);
        let mut codes: Vec<Vec<u8>> = (0..80).map(|len| random.code(len)).collect();
        // the furthest read: each PUSH as the last byte, reached through a mark on every byte
        codes.extend((0x60..=0x7f).map(|push| [vec![0x5b; 9], vec![push]].concat()));
        for code in codes {
            let (canonical_padded, canonical_table) = canonical(&code);
            for table_len in 0..code.len().div_ceil(8) + 4 {
                for padding in [0, 1, 32, 33, 34, 100] {
                    let mut padded = code.clone();
                    padded.resize(code.len() + padding, 0x7f);
                    let table = vec![0xff; table_len];
                    let stored = blob(B256::ZERO, code.len() as u64, &padded, &table);
                    let load = || deserialized(&stored).unwrap();
                    run(load(), SpecId::AMSTERDAM);
                    if table_len != code.len().div_ceil(8) {
                        let expected = blob(
                            B256::ZERO,
                            code.len() as u64,
                            &canonical_padded,
                            &canonical_table,
                        );
                        assert_eq!(
                            serialized(&load()),
                            expected,
                            "a table of {table_len} bytes"
                        );
                    }
                }
            }
            // a length below the real one cuts code and table, one above it needs stored bytes
            for len in 0..canonical_padded.len() as u64 + 3 {
                for table_len in [canonical_table.len(), (len as usize).div_ceil(8)] {
                    let table = vec![0xff; table_len];
                    let stored = blob(B256::ZERO, len, &canonical_padded, &table);
                    match deserialized(&stored) {
                        Ok(loaded) => {
                            assert_eq!(loaded.len() as u64, len);
                            run(loaded, SpecId::AMSTERDAM);
                        }
                        Err(_) => assert!(len > canonical_padded.len() as u64),
                    }
                }
            }
        }
    }

    #[test]
    fn a_length_that_the_blob_cannot_hold_is_an_error() {
        let stored = blob(B256::ZERO, 1, &[0x5b, 0], &[1]);
        assert!(deserialized(&stored).is_ok());
        // the lengths of the code, of the padded code and of the table
        for at in [32, 40, 50] {
            for len in [4, u32::MAX as u64 + 2, u64::MAX] {
                let mut forged = stored.clone();
                forged[at..at + 8].copy_from_slice(&len.to_le_bytes());
                assert!(deserialized(&forged).is_err(), "{len} at {at}");
            }
        }
    }

    /// The trust that `deserialize` describes: nothing but the account's code hash and the
    /// runtime that wrote the blob stands between a false mark and a jump into push data.
    #[test]
    fn stored_jump_table_is_taken_without_analysis_and_stored_padding_is_not() {
        // PUSH1 JUMPDEST, PUSH32 without its data
        let code = [0x60, 0x5b, 0x7f];
        let stored = blob(B256::ZERO, 3, &code, &[0b010]);
        let loaded = deserialized(&stored).unwrap();
        assert_eq!(serialized(&loaded), stored);
        let bytecode = loaded.into_bytecode();
        let table = bytecode.legacy_jump_table().unwrap();
        assert_eq!(
            [0, 1, 2, 3].map(|pc| table.is_valid(pc)),
            [false, true, false, false]
        );
        assert_eq!(bytecode.original_byte_slice(), &code);
        assert_eq!(bytecode.bytecode()[3..], [0; 33]);
    }

    #[test]
    fn test_analyzed_bytecode_encoding() {
        let bytecode = [
            0x60, 0x03, // PUSH1 3
            0x56, // JUMP
            0x5b, // JUMPDEST
        ];
        let original_bytecode = AnalyzedBytecode::new(bytecode.into(), B256::ZERO);
        let mut raw = vec![0u8; original_bytecode.hint_size()];
        original_bytecode.serialize(&mut raw).unwrap();
        let new_bytecode = deserialized(&raw).unwrap();
        assert_eq!(original_bytecode.bytecode, new_bytecode.bytecode);
        assert_eq!(original_bytecode.len, new_bytecode.len);
        assert_eq!(
            original_bytecode.jump_table.as_slice(),
            new_bytecode.jump_table.as_slice()
        );
        for (pc, _) in bytecode.iter().enumerate() {
            assert_eq!(
                original_bytecode.jump_table.is_valid(pc),
                new_bytecode.jump_table.is_valid(pc)
            );
        }
    }

    #[test]
    fn test_analyzed_bytecode() {
        let bytecode = hex!("0x608060405234801561000f575f80fd5b506004361061003f575f3560e01c80633b2e97481461004357806345773e4e1461007357806348b8bcc314610091575b5f80fd5b61005d600480360381019061005891906102e5565b6100af565b60405161006a919061039a565b60405180910390f35b61007b6100dd565b604051610088919061039a565b60405180910390f35b61009961011a565b6040516100a6919061039a565b60405180910390f35b60605f8273ffffffffffffffffffffffffffffffffffffffff163190506100d58161012f565b915050919050565b60606040518060400160405280600b81526020017f48656c6c6f20576f726c64000000000000000000000000000000000000000000815250905090565b60605f4790506101298161012f565b91505090565b60605f8203610175576040518060400160405280600181526020017f30000000000000000000000000000000000000000000000000000000000000008152509050610282565b5f8290505f5b5f82146101a457808061018d906103f0565b915050600a8261019d9190610464565b915061017b565b5f8167ffffffffffffffff8111156101bf576101be610494565b5b6040519080825280601f01601f1916602001820160405280156101f15781602001600182028036833780820191505090505b5090505b5f851461027b578180610207906104c1565b925050600a8561021791906104e8565b60306102239190610518565b60f81b8183815181106102395761023861054b565b5b60200101907effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff191690815f1a905350600a856102749190610464565b94506101f5565b8093505050505b919050565b5f80fd5b5f73ffffffffffffffffffffffffffffffffffffffff82169050919050565b5f6102b48261028b565b9050919050565b6102c4816102aa565b81146102ce575f80fd5b50565b5f813590506102df816102bb565b92915050565b5f602082840312156102fa576102f9610287565b5b5f610307848285016102d1565b91505092915050565b5f81519050919050565b5f82825260208201905092915050565b5f5b8381101561034757808201518184015260208101905061032c565b5f8484015250505050565b5f601f19601f8301169050919050565b5f61036c82610310565b610376818561031a565b935061038681856020860161032a565b61038f81610352565b840191505092915050565b5f6020820190508181035f8301526103b28184610362565b905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601160045260245ffd5b5f819050919050565b5f6103fa826103e7565b91507fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff820361042c5761042b6103ba565b5b600182019050919050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52601260045260245ffd5b5f61046e826103e7565b9150610479836103e7565b92508261048957610488610437565b5b828204905092915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52604160045260245ffd5b5f6104cb826103e7565b91505f82036104dd576104dc6103ba565b5b600182039050919050565b5f6104f2826103e7565b91506104fd836103e7565b92508261050d5761050c610437565b5b828206905092915050565b5f610522826103e7565b915061052d836103e7565b9250828201905080821115610545576105446103ba565b5b92915050565b7f4e487b71000000000000000000000000000000000000000000000000000000005f52603260045260245ffdfea2646970667358221220feebf5ace29c3c3146cb63bf7ca9009c2005f349075639d267cfbd817adde3e564736f6c63430008180033");
        let original_bytecode = AnalyzedBytecode::new(bytecode.into(), B256::ZERO);
        assert!(original_bytecode.jump_table.is_valid(0x039a));
        let mut raw = vec![0u8; original_bytecode.hint_size()];
        original_bytecode.serialize(&mut raw).unwrap();
        let new_bytecode = deserialized(&raw).unwrap();
        assert!(new_bytecode.jump_table.is_valid(0x039a));
    }
}
