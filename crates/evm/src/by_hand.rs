//! The common instructions of the EVM in hand-written RISC-V, for the program that is proved.
//!
//! `evm_loop` runs from an instruction on, for as long as it can do whole ones, and stops in front of
//! the first that it leaves: one that it does not know, that fails, or that needs more memory than
//! the buffer has. That one is done by revm's own [`step`](Interpreter::step), which gives every
//! failure its name and asks the host. So the loop decides nothing alone: what it does is what `step`
//! would have done, and the state is revm's own at each border. One thing it takes on trust where
//! `step` looks: a byte that the jump table marks is a JUMPDEST, by what
//! [`AnalyzedBytecode::deserialize`](crate::bytecode::AnalyzedBytecode::deserialize) rests on. And it
//! reads no end of the code: that a STOP is there rests on the same, see `into_bytecode` beside it.
//!
//! The program that links this crate gives the function, and with it holds to [`State`]: only its
//! machine has instructions of 256 bits. In our programs it is `evm_loop.s` of their `openvm` crate.
use crate::{bytecode::PADDING, opcodes::build_gas_table, types::InterruptingInterpreter};
use core::{
    cell::{Cell, UnsafeCell},
    mem::{align_of, offset_of},
    ptr,
};
use fluentbase_sdk::U256;
use revm_bytecode::opcode::*;
use revm_interpreter::{
    interpreter::note_grown_memory, interpreter_types::Jumps, CallInput, GasTable, Host,
    InstructionTable, Interpreter, InterpreterAction, STACK_LIMIT,
};

/// The opcodes that the loop has a handler for.
///
/// None of them asks the host. One that does can run twice, and the second time takes the host's answer
/// out of the interpreter, which the loop does not know of. Such an opcode has no price in the table
/// of [`build_gas_table`], for it is charged by the host.
static KNOWN: [bool; 256] = KNOWN_OPCODES;
const KNOWN_OPCODES: [bool; 256] = {
    let mut known = [false; 256];
    let single = [
        ADD,
        MUL,
        SUB,
        SIGNEXTEND,
        LT,
        GT,
        SLT,
        SGT,
        EQ,
        ISZERO,
        AND,
        OR,
        XOR,
        NOT,
        SHL,
        SHR,
        SAR,
        CALLDATALOAD,
        POP,
        MLOAD,
        MSTORE,
        JUMP,
        JUMPI,
        JUMPDEST,
    ];
    let mut at = 0;
    while at < single.len() {
        known[single[at] as usize] = true;
        at += 1;
    }
    let mut opcode = PUSH0;
    while opcode <= SWAP16 {
        known[opcode as usize] = true;
        opcode += 1;
    }
    known
};

const _: () = {
    let prices = build_gas_table();
    let mut opcode = 0;
    while opcode < 256 {
        assert!(!KNOWN_OPCODES[opcode] || prices[opcode] != 0);
        opcode += 1;
    }
};

/// Whether the loop has a handler for `opcode`.
pub fn is_known(opcode: u8) -> bool {
    KNOWN[usize::from(opcode)]
}

/// A frame with this much gas or more left is done by `step` alone: the loop takes a price off and
/// looks at the sign.
const GAS_END: u64 = 1 << 29;
/// The longest memory that the loop makes. Up to here its price is a small number.
const LONGEST_MEMORY: usize = 1 << 16;

/// What the loop knows of a frame, but for what it takes in registers. The assembly names each place
/// by its distance.
#[repr(C, align(32))]
struct State {
    /// A word of zeros.
    zero: [u32; 8],
    /// The word `2^256 - 1`.
    ones: [u32; 8],
    /// A word of the loop's own whose highest seven parts stay zero.
    number: [u32; 8],
    /// A word of the loop's own.
    scratch: [u32; 8],
    /// Where the loop stopped, one behind the top of the stack and what is left of the gas.
    instruction: *const u8,
    top: *mut U256,
    gas: u32,
    code: *const u8,
    code_length: usize,
    /// One bit for each byte of the code.
    jump_targets: *const u8,
    memory: *mut u8,
    memory_length: usize,
    /// At how many places a word can be read.
    memory_last: usize,
    memory_room: usize,
    /// What the length of the memory has cost in all.
    memory_price: u32,
    input: *const u8,
    /// At how many places a word can be read.
    input_last: usize,
    /// More words of the loop's own, and registers that it keeps here.
    upper: [u32; 8],
    kept: [u32; 2],
}

const _: () = {
    assert!(offset_of!(State, ones) == 32);
    assert!(offset_of!(State, number) == 64);
    assert!(offset_of!(State, scratch) == 96);
    assert!(offset_of!(State, instruction) == 128);
    assert!(offset_of!(State, input_last) == 176);
    assert!(offset_of!(State, kept) == 212);
    // a word of the stack is where the instructions of 256 bits can take it
    assert!(align_of::<U256>() >= 4);
};

extern "C" {
    /// Runs from `instruction` on and leaves where it stopped in `state`.
    ///
    /// # Safety
    ///
    /// - `state` has the layout and the words of [`State`], and says what is so of the frame.
    /// - `instruction` is in the code, behind which [`PADDING`] bytes can be read, and a run from
    ///   there on comes to a STOP among them, if to nothing before.
    /// - The stack has room from `stack` to `stack_end`, its words are initialized up to `top`, and
    ///   `gas` is below [`GAS_END`].
    fn evm_loop(
        state: *mut State,
        instruction: *const u8,
        top: *mut U256,
        gas: u32,
        stack: *mut U256,
        stack_end: *mut U256,
    );
}

/// The one [`State`], with its constant words made once for all frames.
struct Place {
    taken: Cell<bool>,
    state: UnsafeCell<State>,
}

// SAFETY: a program for this machine has one thread.
unsafe impl Sync for Place {}

static PLACE: Place = Place {
    taken: Cell::new(false),
    state: UnsafeCell::new(State {
        zero: [0; 8],
        ones: [u32::MAX; 8],
        number: [0; 8],
        scratch: [0; 8],
        instruction: ptr::null(),
        top: ptr::null_mut(),
        gas: 0,
        code: ptr::null(),
        code_length: 0,
        jump_targets: ptr::null(),
        memory: ptr::null_mut(),
        memory_length: 0,
        memory_last: 0,
        memory_room: 0,
        memory_price: 0,
        input: ptr::null(),
        input_last: 0,
        upper: [0; 8],
        kept: [0; 2],
    }),
};

/// At how many places of an area of this `length` a whole word begins.
const fn words_begin(length: usize) -> usize {
    length.saturating_sub(31)
}

/// The loop over the code, the stack and the call data of one interpreter. One exists at a time.
pub struct ByHand {
    state: &'static mut State,
    stack: *mut U256,
}

impl Drop for ByHand {
    fn drop(&mut self) {
        PLACE.taken.set(false);
    }
}

impl ByHand {
    /// Takes what stays the same while `interpreter` runs.
    ///
    /// # Panics
    ///
    /// Panics where another one exists, where fewer than [`PADDING`] bytes can be read behind the
    /// code, and where the stack has no room.
    pub fn new(interpreter: &mut Interpreter<InterruptingInterpreter>) -> Self {
        assert!(!PLACE.taken.replace(true), "a frame runs within another");
        // SAFETY: nobody else has it, by the assertion.
        let state = unsafe { &mut *PLACE.state.get() };
        let code = interpreter.bytecode.bytes_ref();
        let targets = interpreter.bytecode.legacy_jump_table();
        // without a table every jump is left to `step`
        let (targets, length) = targets.map_or((ptr::null(), 0), |table| {
            (table.as_slice().as_ptr(), table.len())
        });
        assert!(code.len() >= length + PADDING, "the code lacks its padding");
        state.code = code.as_ptr();
        state.code_length = length;
        state.jump_targets = targets;
        (state.input, state.input_last) = match &interpreter.input.input {
            CallInput::Bytes(input) => (input.as_ptr(), words_begin(input.len())),
            CallInput::SharedBuffer(_) => (ptr::null(), 0),
        };
        let stack = interpreter.stack.data_mut();
        assert!(stack.capacity() >= STACK_LIMIT, "the stack lacks its room");
        Self {
            state,
            stack: stack.as_mut_ptr(),
        }
    }

    /// Runs from the next instruction on, and leaves `interpreter` in front of the first that is to be
    /// done by `step`. That can be the next one.
    ///
    /// # Panics
    ///
    /// Panics where the buffer of the memory does not begin at a word.
    ///
    /// # Safety
    ///
    /// - `interpreter` is the one given to [`Self::new`], and its code, call data and the buffer of its
    ///   stack are the same since then.
    /// - Its code comes from `AnalyzedBytecode::into_bytecode`. In a copy the [`PADDING`] bytes
    ///   behind the code are zeros. Where the code runs in its metadata they are only there: that it
    ///   ends in front of those that are no padding rests on the canonical writer of the metadata, as
    ///   the marks of the jump table do.
    #[inline]
    pub unsafe fn enter(&mut self, interpreter: &mut Interpreter<InterruptingInterpreter>) {
        let gas = interpreter.gas.remaining();
        if gas >= GAS_END {
            return;
        }
        let state = &mut *self.state;
        let (memory, length, room) = interpreter.memory.as_raw_parts_mut();
        assert!(memory.addr() % 4 == 0, "the memory is off a word");
        state.memory = memory;
        state.memory_length = length;
        state.memory_last = words_begin(length);
        state.memory_room = room.min(LONGEST_MEMORY);
        // One that does not fit is of a memory longer than the room, which the loop does not grow.
        state.memory_price = interpreter.gas.memory().expansion_cost as u32;
        let (code, stack) = (state.code, self.stack);
        // SAFETY: the code, the stack and the call data are those of `new`, by the caller; the memory
        // was asked for just now, and nothing refers to it or to the stack while the loop runs. Code
        // that `step` runs stops at the latest at the STOP that the caller vouches for, so the next
        // instruction is in front of it. The loop makes the stack no longer than its room, and writes
        // each word of stack and memory before it counts it. A growth of the memory is noted with the
        // price that the loop took.
        unsafe {
            evm_loop(
                state,
                code.add(interpreter.bytecode.pc()),
                stack.add(interpreter.stack.len()),
                gas as u32,
                stack,
                stack.add(STACK_LIMIT),
            );
            let instruction = state.instruction.offset_from_unsigned(code);
            interpreter.bytecode.absolute_jump(instruction);
            let depth = state.top.offset_from_unsigned(stack);
            interpreter.stack.data_mut().set_len(depth);
            interpreter.gas.set_remaining(state.gas.into());
            if state.memory_length != length {
                note_grown_memory(
                    &mut interpreter.gas,
                    &mut interpreter.memory,
                    state.memory_length / 32,
                    state.memory_price.into(),
                );
            }
        }
    }
}

/// [`Interpreter::run_plain`], with the loop in front of each step.
pub fn run<H: Host + ?Sized>(
    interpreter: &mut Interpreter<InterruptingInterpreter>,
    instruction_table: &InstructionTable<InterruptingInterpreter, H>,
    gas_table: &GasTable,
    host: &mut H,
) -> InterpreterAction {
    let mut by_hand = ByHand::new(interpreter);
    let result = loop {
        if is_known(interpreter.bytecode.opcode()) {
            // SAFETY: a step replaces none of the three.
            unsafe { by_hand.enter(interpreter) };
        }
        if let Err(result) = interpreter.step(instruction_table, gas_table, host) {
            break result;
        }
    };
    drop(by_hand);
    interpreter.finish(result)
}
