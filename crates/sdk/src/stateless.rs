//! Raw-frame API for applications that do not access blockchain state.
use crate::{ExitCode, NativeAPI};

/// Input/output, fuel and termination for a fresh, stateless invocation.
///
/// Input starts at byte zero: there is no `SharedContextInputV1` header. Cryptography is
/// available separately through [`crate::crypto`]. Storage, account/block context, logs,
/// nested calls, resumptions and return data are deliberately absent.
///
/// This is an SDK capability boundary, not a sandbox. Hosts and proof engines must still
/// reject unsupported imports in untrusted Wasm; low-level SDK bindings remain public.
///
/// ```compile_fail
/// use fluentbase_sdk::{StatelessAPI, U256};
/// fn store(mut sdk: impl StatelessAPI) {
///     sdk.write_storage(U256::ZERO, U256::ZERO);
/// }
/// ```
/// ```compile_fail
/// use fluentbase_sdk::{StatelessAPI, B256};
/// fn call(sdk: impl StatelessAPI) {
///     sdk.native_exec(B256::ZERO, Default::default(), None, 0);
/// }
/// ```
/// ```compile_fail
/// use fluentbase_sdk::StatelessAPI;
/// fn account(sdk: impl StatelessAPI) {
///     sdk.context();
/// }
/// ```
/// ```compile_fail
/// use fluentbase_sdk::StatelessAPI;
/// fn child_output(sdk: impl StatelessAPI) {
///     sdk.return_data();
/// }
/// ```
pub trait StatelessAPI {
    /// Read raw invocation bytes. Bounds failures follow the native host ABI.
    fn read(&self, target: &mut [u8], offset: u32);
    fn input_size(&self) -> u32;
    /// Append bytes to this invocation's fresh output buffer.
    fn write<T: AsRef<[u8]>>(&mut self, output: T);
    fn charge_fuel(&self, fuel_consumed: u64);
    fn fuel(&self) -> u64;
    fn native_exit(&self, exit_code: ExitCode) -> !;
    /// Diagnostic output only; hosts may suppress printing.
    fn debug_log(message: &str);

    fn exit(&self) -> ! {
        self.native_exit(ExitCode::Ok)
    }

    fn panic(&self) -> ! {
        self.native_exit(ExitCode::Panic)
    }
}

/// Adapts a native host to [`StatelessAPI`] without exposing the underlying host.
/// It does not implement `SharedAPI`, `StorageAPI` or `NativeAPI`.
pub struct StatelessContextImpl<API> {
    native_sdk: API,
}

impl<API: NativeAPI> StatelessContextImpl<API> {
    pub fn new(native_sdk: API) -> Self {
        Self { native_sdk }
    }
}

impl<API: NativeAPI> StatelessAPI for StatelessContextImpl<API> {
    fn read(&self, target: &mut [u8], offset: u32) {
        self.native_sdk.read(target, offset);
    }

    fn input_size(&self) -> u32 {
        self.native_sdk.input_size()
    }

    fn write<T: AsRef<[u8]>>(&mut self, output: T) {
        self.native_sdk.write(output.as_ref());
    }

    fn charge_fuel(&self, fuel_consumed: u64) {
        self.native_sdk.charge_fuel(fuel_consumed);
    }

    fn fuel(&self) -> u64 {
        self.native_sdk.fuel()
    }

    fn native_exit(&self, exit_code: ExitCode) -> ! {
        self.native_sdk.exit(exit_code)
    }

    fn debug_log(message: &str) {
        API::debug_log(message);
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::BytecodeOrHash;
    use alloc::{borrow::Cow, rc::Rc, vec::Vec};
    use core::cell::RefCell;

    #[derive(Default)]
    struct Frame {
        input: Vec<u8>,
        output: Vec<u8>,
        fuel: u64,
    }

    struct MockNative(Rc<RefCell<Frame>>);

    impl NativeAPI for MockNative {
        fn exit(&self, code: ExitCode) -> ! {
            std::panic::panic_any(code)
        }
        fn read(&self, target: &mut [u8], offset: u32) {
            let frame = self.0.borrow();
            target.copy_from_slice(&frame.input[offset as usize..offset as usize + target.len()]);
        }
        fn input_size(&self) -> u32 {
            self.0.borrow().input.len().try_into().unwrap()
        }
        fn write(&self, value: &[u8]) {
            self.0.borrow_mut().output.extend_from_slice(value);
        }
        fn fuel(&self) -> u64 {
            self.0.borrow().fuel
        }
        fn charge_fuel(&self, fuel: u64) {
            self.0.borrow_mut().fuel -= fuel;
        }
        fn debug_log(message: &str) {
            assert_eq!(message, "diagnostic");
        }
        fn state(&self) -> u32 {
            panic!("state is unavailable")
        }
        fn output_size(&self) -> u32 {
            panic!("return data is unavailable")
        }
        fn read_output(&self, _: &mut [u8], _: u32) {
            panic!("return data is unavailable")
        }
        fn exec(
            &self,
            _: BytecodeOrHash,
            _: Cow<'_, [u8]>,
            _: Option<u64>,
            _: u32,
        ) -> (u64, i64, i32) {
            panic!("exec is unavailable")
        }
        fn resume(&self, _: u32, _: &[u8], _: i32, _: u64, _: i64) -> (u64, i64, i32) {
            panic!("resume is unavailable")
        }
        fn forward_output(&self, _: u32, _: u32) {
            panic!("return data is unavailable")
        }
        fn enter_unconstrained(&self) {
            panic!("unconstrained execution is unavailable")
        }
        fn exit_unconstrained(&self) {
            panic!("unconstrained execution is unavailable")
        }
        fn write_fd(&self, _: u32, _: &[u8]) {
            panic!("file descriptors are unavailable")
        }
    }

    #[test]
    fn raw_io_has_no_context_header_and_appends_to_a_fresh_output() {
        let frame = Rc::new(RefCell::new(Frame {
            input: b"raw".to_vec(),
            ..Frame::default()
        }));
        let mut sdk = StatelessContextImpl::new(MockNative(frame.clone()));
        assert_eq!(sdk.input_size(), 3);
        let mut bytes = [0; 3];
        sdk.read(&mut bytes, 0);
        assert_eq!(&bytes, b"raw");
        sdk.read(&mut bytes[..2], 1);
        assert_eq!(&bytes[..2], b"aw");
        sdk.read(&mut [], 3);
        sdk.write(b"Hello, ");
        sdk.write(b"World!");
        assert_eq!(frame.borrow().output, b"Hello, World!");
        let other = StatelessContextImpl::new(MockNative(Rc::new(RefCell::new(Frame::default()))));
        assert_eq!(other.input_size(), 0);
        other.read(&mut [], 0);
    }

    #[test]
    fn fuel_keeps_all_u64_bits_and_diagnostics_do_not_require_state() {
        let frame = Rc::new(RefCell::new(Frame {
            fuel: 1 << 40,
            ..Frame::default()
        }));
        let sdk = StatelessContextImpl::new(MockNative(frame));
        sdk.charge_fuel((1 << 32) + 7);
        assert_eq!(sdk.fuel(), (1 << 40) - (1 << 32) - 7);
        StatelessContextImpl::<MockNative>::debug_log("diagnostic");
    }

    #[test]
    fn termination_preserves_the_native_exit_code() {
        for expected in [
            ExitCode::Ok,
            ExitCode::Panic,
            ExitCode::MalformedBuiltinParams,
        ] {
            let result = std::panic::catch_unwind(|| {
                let sdk =
                    StatelessContextImpl::new(MockNative(Rc::new(RefCell::new(Frame::default()))));
                match expected {
                    ExitCode::Ok => sdk.exit(),
                    ExitCode::Panic => sdk.panic(),
                    _ => sdk.native_exit(expected),
                }
            });
            assert_eq!(
                result.unwrap_err().downcast_ref::<ExitCode>(),
                Some(&expected)
            );
        }
    }
}
