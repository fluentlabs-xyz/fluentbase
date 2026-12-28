//! The rWasm that contracts of the chain hand over to be stored as code.
use fluentbase_sdk::{
    admit_rwasm_maybe_system,
    rwasm_core::v2::{DecodeError, Error, Module},
    Address,
};
use std::sync::Arc;

/// The module at the start of `raw` and its length in bytes. The caller makes an error of the frame
/// out of `None`, and that is a result of the chain.
///
/// # Panics
///
/// With the feature `proving`, for a module of a version that this build does not know. The nodes may
/// know it already: to them the frame succeeds, so a proof of its error would be a proof of a false
/// block. The versions of the stack form are known, and refused by every node.
pub(crate) fn module_to_store(raw: &[u8]) -> Option<(Arc<Module>, usize)> {
    match Module::decode_prefix(raw) {
        Ok((module, length)) => Some((Arc::new(module), length)),
        Err(Error::Decode(DecodeError::UnsupportedVersion(version)))
            if cfg!(feature = "proving") =>
        {
            panic!("a contract stores rWasm of version {version}, which this program does not know")
        }
        Err(_) => None,
    }
}

/// The module that `raw` is, with nothing behind it, if an upgrade can put it at `address`. For
/// `None` and a panic see [`module_to_store`].
pub(crate) fn module_to_install(address: &Address, raw: &[u8]) -> Option<Arc<Module>> {
    let (module, length) = module_to_store(raw)?;
    if length != raw.len() {
        return None;
    }
    match admit_rwasm_maybe_system(address, &module) {
        Ok(()) => Some(module),
        Err(error) => {
            tracing::warn!(%address, %error, "revm: the upgrade is refused");
            None
        }
    }
}
