#![cfg_attr(target_arch = "wasm32", no_std, no_main)]
extern crate fluentbase_sdk;

use fluentbase_sdk::{compile_wasm_to_rwasm, entrypoint, SharedAPI};

pub fn main_entry(mut sdk: impl SharedAPI) {
    let wasm_binary = sdk.bytes_input();
    let compiled = compile_wasm_to_rwasm(&wasm_binary).expect("failed to compile");
    sdk.write(&compiled.bytes);
}

entrypoint!(main_entry);
