//! The install test plugin with a V1 entry point beside the V2 one, which
//! the install service must refuse before loading: the loader falls back to
//! V1 when the V2 check fails. A package of its own rather than a feature of
//! the shared source, so that no feature selection (`--all-features`) adds
//! the symbol to the other test plugins.

#[path = "../../install_test/src/lib.rs"]
mod install_test;

/// Never called, as the refusal reads the symbol table only.
#[unsafe(no_mangle)]
pub extern "C" fn load_multi_method_plugin() {}
