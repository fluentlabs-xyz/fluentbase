#![cfg_attr(target_arch = "wasm32", no_std, no_main)]
extern crate alloc;

use fluentbase_sdk::{stateless_entrypoint, StatelessAPI};

pub fn hello_world(mut sdk: impl StatelessAPI) {
    sdk.write(b"Hello, World!");
}

stateless_entrypoint!(hello_world);
