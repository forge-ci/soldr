/// Only a unit or Nextest integration harness may opt out of compiler caching.
/// Legacy scripts may still supply the deprecated flag during the #5675 migration.
pub(crate) fn test_cache_opt_out_allowed() -> bool {
    cfg!(test)
        || crate::core::EnvKey::NextestTestName
            .get_os()
            .is_some_and(|name| !name.is_empty())
}
