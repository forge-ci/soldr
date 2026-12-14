//! Opt-in platform trust roots for every soldr HTTP client (soldr#4810).
//!
//! soldr's clients use rustls with the bundled webpki roots. A host whose
//! HTTPS goes through an intercepting cache (the Dell umbrella cache,
//! gh-runner#365) needs its local CA trusted too. `SOLDR_TLS_PLATFORM_ROOTS=1`
//! (or kernal-api's own `KERNAL_API_TLS_PLATFORM_ROOTS=1`) adds the OS trust
//! store, or `SSL_CERT_FILE` / `SSL_CERT_DIR` when set, on top of the bundled
//! roots. Default off: without the env, trust is unchanged.

/// soldr's spelling of the opt-in.
pub const TLS_PLATFORM_ROOTS_ENV_VAR: &str = "SOLDR_TLS_PLATFORM_ROOTS";

/// Apply `SOLDR_TLS_PLATFORM_ROOTS` process-wide. Called once at process
/// entry, before any client is built; clients built afterwards pick it up.
/// Returns whether platform roots are now enabled.
pub fn apply_platform_roots_env() -> bool {
    apply_platform_roots(
        soldr_core::core::EnvKey::SoldrTlsPlatformRoots
            .get_os()
            .as_deref(),
    )
}

fn apply_platform_roots(value: Option<&std::ffi::OsStr>) -> bool {
    if kernal_api::http::env_requests_platform_roots(value) {
        kernal_api::http::set_default_platform_roots(true);
    }
    kernal_api::http::platform_roots_enabled()
}

#[cfg(test)]
mod tests {
    use super::apply_platform_roots;
    use std::ffi::OsStr;

    // One test: the setter is process-global and one-way.
    #[test]
    fn opt_in_enables_platform_roots_only_when_set() {
        assert_eq!(
            crate::core::EnvKey::KernalApiTlsPlatformRoots.name(),
            kernal_api::http::PLATFORM_ROOTS_ENV
        );
        let inherited = crate::core::EnvKey::KernalApiTlsPlatformRoots
            .get_os()
            .is_some_and(|value| kernal_api::http::env_requests_platform_roots(Some(&value)));
        if !inherited {
            assert!(!apply_platform_roots(None));
            assert!(!apply_platform_roots(Some(OsStr::new("0"))));
        }
        assert!(apply_platform_roots(Some(OsStr::new("1"))));
        assert!(kernal_api::http::platform_roots_enabled());
    }
}
