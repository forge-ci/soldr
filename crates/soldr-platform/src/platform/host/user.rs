//! Current-user identity and elevation state.

pub use crate::platform_imp::host::user::{
    is_elevated, is_owned_by_current_uid, relaunch_elevated, uid,
};
