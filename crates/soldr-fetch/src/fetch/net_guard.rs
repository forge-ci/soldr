//! Test-only guard enforcing zero outbound HTTP activity.
//!
//! When `SOLDR_TEST_NO_NETWORK=1` is set, constructing an HTTP client returns
//! an immediate error naming the caller. Enforcing the check at HTTP client
//! construction covers every fetch path—including modules with custom retry
//! loops that do not route through [`super::retry::with_backoff`].
//!
//! The environment variable propagates to child `soldr` processes under
//! `isolated_soldr_command`.
//!
//! Boundaries:
//! * Blocks *all* HTTP client construction, including localhost test servers;
//!   do not arm it in suites that intentionally query a local mock server.
//! * Arm only in suites audited to perform no network fetches on a cold cache;
//!   a passing local run on a warm cache is not sufficient proof.

use crate::core::SoldrError;

/// Set to a truthy value to refuse all outbound HTTP. Test-only: the
/// production paths never set it, and an unset var is the normal case.
pub(crate) const NO_NETWORK_ENV_VAR: &str = "SOLDR_TEST_NO_NETWORK";

// Thread-local override used only by unit tests so verifying client wiring
// never mutates process-wide `SOLDR_TEST_NO_NETWORK` across parallel test
// threads (soldr#4041).
#[cfg(test)]
thread_local! {
    static TEST_OVERRIDE: std::cell::RefCell<Option<Option<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Error out when the caller is inside a no-network test.
///
/// `what` names the fetch, because the whole point is that the failure
/// says which code path reached for the network rather than leaving
/// someone to bisect a timeout.
pub(crate) fn ensure_network_allowed(what: &str) -> Result<(), SoldrError> {
    #[cfg(test)]
    if let Some(override_val) = TEST_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return ensure_network_allowed_with(override_val.as_deref(), what);
    }
    let env_val = soldr_core::core::EnvKey::SoldrTestNoNetwork.get_os();
    let env_str = env_val.as_ref().map(|value| value.to_string_lossy());
    ensure_network_allowed_with(env_str.as_deref(), what)
}

/// Pure, injectable core of [`ensure_network_allowed`] (soldr#4041).
pub(crate) fn ensure_network_allowed_with(
    env_val: Option<&str>,
    what: &str,
) -> Result<(), SoldrError> {
    if !no_network_enabled_value(env_val) {
        return Ok(());
    }
    Err(SoldrError::TripwireBlocked {
        env_var: NO_NETWORK_ENV_VAR,
        message: format!(
            "{NO_NETWORK_ENV_VAR} is set: refusing to build an HTTP client for {what}. \
             A test that sets this asserts it performs no network I/O, so this is a \
             code path reaching for the network that the test did not account for \
             -- not a flake. See soldr#2159."
        ),
    })
}

fn no_network_enabled_value(env_val: Option<&str>) -> bool {
    let Some(raw) = env_val else {
        return false;
    };
    let trimmed = raw.trim();
    !(trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ThreadOverrideGuard {
        previous: Option<Option<String>>,
    }

    impl ThreadOverrideGuard {
        fn set(value: Option<&str>) -> Self {
            let previous =
                TEST_OVERRIDE.with(|slot| slot.borrow_mut().replace(value.map(str::to_string)));
            Self { previous }
        }
    }

    impl Drop for ThreadOverrideGuard {
        fn drop(&mut self) {
            TEST_OVERRIDE.with(|slot| {
                *slot.borrow_mut() = self.previous.take();
            });
        }
    }

    #[test]
    fn unset_allows_the_network() {
        assert!(ensure_network_allowed_with(None, "the catalogue").is_ok());
    }

    #[test]
    fn a_truthy_value_refuses_and_names_the_fetch() {
        let err = ensure_network_allowed_with(Some("1"), "managed zig").expect_err("must refuse");
        let rendered = err.to_string();
        // Naming the fetch is the feature: #2159 cost four rounds
        // precisely because the stall named nothing.
        assert!(rendered.contains("managed zig"), "{rendered}");
        assert!(rendered.contains("soldr#2159"), "{rendered}");
    }

    #[test]
    fn the_guard_is_wired_into_a_real_client_constructor() {
        // The unit tests above only prove the predicate. This proves the
        // guard is actually reached from a constructor -- otherwise the
        // module could be correct and connected to nothing, which is the
        // failure mode a hermeticity guard can least afford. Uses a
        // thread-local override so parallel tests never observe global env
        // mutation (soldr#4041).
        let refused = {
            let _guard = ThreadOverrideGuard::set(Some("1"));
            super::super::stream_download::control_http_client("test")
        };
        let Err(err) = refused else {
            panic!("http_client must refuse under the guard");
        };
        assert!(err.to_string().contains(NO_NETWORK_ENV_VAR), "{err}");

        // ...and that it is off when unset, or every real fetch breaks.
        let _guard = ThreadOverrideGuard::set(None);
        assert!(super::super::stream_download::control_http_client("test").is_ok());
    }

    #[test]
    fn falsy_spellings_leave_the_network_alone() {
        for falsy in ["0", "false", "no", "off", ""] {
            assert!(
                ensure_network_allowed_with(Some(falsy), "x").is_ok(),
                "{falsy:?} must not enable the guard"
            );
        }
    }
}
