//! Typed Dylint execution state replacing `DylintScope`'s bool soup
//! (`requested: bool` + `entrypoint: bool` + `Option<Plan>`, soldr#5136).

use super::SubcommandToolBootstrap;

/// Closed set of Dylint execution states for one `soldr cargo` invocation.
///
/// Makes `entrypoint == true` without a resolved plan/bootstrap and `Inactive`
/// carrying a library store lease unrepresentable.
pub(super) enum DylintExecution {
    Inactive,
    Entrypoint {
        plan: crate::dylint_toolchain::DylintToolchainPlan,
        early_bootstrap: SubcommandToolBootstrap,
        library_key_lease: Option<crate::dylint_library_store::LibraryStoreKeyLease>,
    },
    NestedInherited {
        requested: bool,
        plan: crate::dylint_toolchain::DylintToolchainPlan,
    },
}

impl DylintExecution {
    pub(super) fn into_parts(
        self,
    ) -> (
        bool,
        bool,
        Option<crate::dylint_toolchain::DylintToolchainPlan>,
        Option<SubcommandToolBootstrap>,
        Option<crate::dylint_library_store::LibraryStoreKeyLease>,
    ) {
        match self {
            Self::Inactive => (false, false, None, None, None),
            Self::Entrypoint {
                plan,
                early_bootstrap,
                library_key_lease,
            } => (
                true,
                true,
                Some(plan),
                Some(early_bootstrap),
                library_key_lease,
            ),
            Self::NestedInherited { requested, plan } => (requested, false, Some(plan), None, None),
        }
    }
}
