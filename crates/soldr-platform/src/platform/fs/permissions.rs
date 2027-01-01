//! Owner-only, writable, and executable permission primitives, plus
//! archived-mode restoration (archive traversal stays with the caller).

pub use crate::platform_imp::fs::permissions::{
    default_create_permissions, make_dir_owner_writable, make_executable, make_executable_from,
    make_private, make_writable_like, mode, restore_mode,
};
