//! Re-export of the sealed `RUSTC_WRAPPER` identity mirror in `soldr-core`
//! (soldr#2545, soldr#5133).

pub use crate::core::wrapper_identity::{
    assert_inherited_wrapper_coherent, coherent_wrapper_sources, inherited_identity,
    pin_bare_soldr_wrapper, pin_caller_bare_soldr_wrapper, remove_owned_rustc_wrapper,
    set_owned_rustc_wrapper, WrapperOrigin, EFFECTIVE_WRAPPER_ENV, EFFECTIVE_WRAPPER_ORIGIN_ENV,
    LLVM_COV_PRE_EXISTING_ENV,
};
