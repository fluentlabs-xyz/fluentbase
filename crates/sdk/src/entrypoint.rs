#[macro_export]
macro_rules! basic_entrypoint {
    ($struct_typ:ident) => {
        #[cfg(target_arch = "wasm32")]
        #[no_mangle]
        extern "C" fn deploy() {
            use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext};
            let mut sdk = SharedContextImpl::new(RwasmContext {});
            let mut app = $struct_typ::new(sdk);
            app.deploy();
        }
        #[cfg(target_arch = "wasm32")]
        #[no_mangle]
        extern "C" fn main() {
            use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext};
            let mut sdk = SharedContextImpl::new(RwasmContext {});
            let mut app = $struct_typ::new(sdk);
            app.main();
        }
        #[cfg(target_arch = "wasm32")]
        $crate::define_panic_handler!();
        #[cfg(target_arch = "wasm32")]
        $crate::define_heap_base_allocator!();
        #[cfg(not(target_arch = "wasm32"))]
        pub fn main() {}
    };
}
#[macro_export]
macro_rules! entrypoint_with_storage {
    ($struct_typ:ident) => {
        #[cfg(target_arch = "wasm32")]
        #[no_mangle]
        extern "C" fn deploy() {
            use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext, U256};
            let mut sdk = SharedContextImpl::new(RwasmContext {});
            let mut app = $struct_typ::new(sdk, U256::from(0), 0);
            app.deploy();
        }
        #[cfg(target_arch = "wasm32")]
        #[no_mangle]
        extern "C" fn main() {
            use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext, U256};
            let mut sdk = SharedContextImpl::new(RwasmContext {});
            let mut app = $struct_typ::new(sdk, U256::from(0), 0);
            app.main();
        }
        #[cfg(target_arch = "wasm32")]
        $crate::define_panic_handler!();
        #[cfg(target_arch = "wasm32")]
        $crate::define_heap_base_allocator!();
        #[cfg(not(target_arch = "wasm32"))]
        pub fn main() {}
    };
}

#[macro_export]
macro_rules! define_entrypoint {
    ($main_func:ident, $deploy_func:ident) => {
        #[cfg(target_arch = "wasm32")]
        mod _fluentbase_entrypoint {
            use fluentbase_sdk::SharedAPI;
            #[inline(always)]
            fn __main_entry(sdk: impl SharedAPI) {
                super::$main_func(sdk);
            }
            #[inline(always)]
            fn __deploy_entry(sdk: impl SharedAPI) {
                super::$deploy_func(sdk);
            }
            #[no_mangle]
            extern "C" fn main() {
                use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext};
                let sdk = SharedContextImpl::new(RwasmContext {});
                __main_entry(sdk);
            }
            #[no_mangle]
            extern "C" fn deploy() {
                use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext};
                let sdk = SharedContextImpl::new(RwasmContext {});
                __deploy_entry(sdk);
            }
        }
    };
    ($main_func:ident) => {
        #[cfg(target_arch = "wasm32")]
        mod _fluentbase_entrypoint {
            use fluentbase_sdk::SharedAPI;
            #[inline(always)]
            fn __main_entry(sdk: impl SharedAPI) {
                super::$main_func(sdk);
            }
            #[no_mangle]
            extern "C" fn main() {
                use fluentbase_sdk::{shared::SharedContextImpl, RwasmContext};
                let sdk = SharedContextImpl::new(RwasmContext {});
                __main_entry(sdk);
            }
            #[no_mangle]
            extern "C" fn deploy() {}
        }
    };
}

#[macro_export]
macro_rules! func_entrypoint {
    ($main_func:ident, $deploy_func:ident) => {
        $crate::define_entrypoint!($main_func, $deploy_func);
        $crate::define_panic_handler!();
        $crate::define_heap_base_allocator!();
    };
    ($main_func:ident) => {
        $crate::define_entrypoint!($main_func);
        $crate::define_panic_handler!();
        $crate::define_heap_base_allocator!();
    };
}

#[macro_export]
macro_rules! entrypoint {
    ($main_func:ident, $deploy_func:ident) => {
        $crate::func_entrypoint!($main_func, $deploy_func);
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {}
    };
    ($main_func:ident) => {
        $crate::func_entrypoint!($main_func);
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {}
    };
}

#[macro_export]
macro_rules! system_entrypoint {
    ($main_func:ident, $deploy_func:ident) => {
        #[cfg(target_arch = "wasm32")]
        mod _fluentbase_entrypoint {
            use $crate::{system::SystemContextImpl, RwasmContext};
            #[no_mangle]
            extern "C" fn main() -> i32 {
                let mut sdk = SystemContextImpl::new(RwasmContext {});
                let result = super::$main_func(&mut sdk);
                let exit_code = sdk.finalize(result);
                $crate::BlockListAllocator::gc();
                exit_code.into_i32()
            }
            #[no_mangle]
            extern "C" fn deploy() -> i32 {
                let mut sdk = SystemContextImpl::new(RwasmContext {});
                let result = super::$deploy_func(&mut sdk);
                let exit_code = sdk.finalize(result);
                $crate::BlockListAllocator::gc();
                exit_code.into_i32()
            }
        }
        #[cfg(target_arch = "wasm32")]
        #[panic_handler]
        #[inline(always)]
        unsafe fn panic(info: &core::panic::PanicInfo) -> ! {
            use $crate::{system::SystemContextImpl, RwasmContext};
            SystemContextImpl::<RwasmContext>::panic_handler(info)
        }
        $crate::define_block_list_allocator!();
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {}
    };
    ($main_func:ident) => {
        #[cfg(target_arch = "wasm32")]
        mod _fluentbase_entrypoint {
            use $crate::{system::SystemContextImpl, RwasmContext};
            #[no_mangle]
            extern "C" fn main() -> i32 {
                let mut sdk = SystemContextImpl::new(RwasmContext {});
                let result = super::$main_func(&mut sdk);
                let exit_code = sdk.finalize(result);
                ::fluentbase_sdk::BlockListAllocator::gc();
                exit_code.into_i32()
            }
            #[no_mangle]
            extern "C" fn deploy() {}
        }
        $crate::define_panic_handler!();
        $crate::define_block_list_allocator!();
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {}
    };
}

/// Export a raw-input `main` and empty `deploy` for a stateless application.
/// The application receives [`crate::StatelessContextImpl`], without a chain-context header.
#[macro_export]
macro_rules! stateless_entrypoint {
    ($main_func:ident) => {
        #[cfg(target_arch = "wasm32")]
        mod _fluentbase_stateless_entrypoint {
            #[no_mangle]
            extern "C" fn main() {
                let sdk = $crate::StatelessContextImpl::new($crate::RwasmContext {});
                super::$main_func(sdk);
            }
            #[no_mangle]
            extern "C" fn deploy() {}
        }
        $crate::define_panic_handler!();
        $crate::define_heap_base_allocator!();
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {}
    };
}
