//! The package version a broker `Hello` asks a daemon route for
//! (forge-ci/soldr#5210).
//!
//! One daemon owns a soldr root across package versions (soldr#4339), and a
//! client whose own route cannot start adopts that owner when both speak the
//! same [`PROTOCOL_VERSION`](crate::daemon::protocol::PROTOCOL_VERSION)
//! (soldr#4757). The owner's route admits exactly the owner's package version
//! (`service_definition.rs`: `min_version` + `version_allow_list`), so a Hello
//! for an adopted route must carry the owner's version as `wanted_version`,
//! not the client's own. `client_version` stays the client's truthful version.
//!
//! An adoption is recorded in two places:
//! - in this process, for the front door's own dials (route prewarm, cook's
//!   route hold);
//! - in `SOLDR_BROKER_WANTED_VERSION` for the compiler re-entries it spawns,
//!   as `<service>@<version>`. The value names its route, so a stale value
//!   paired with a different `SOLDR_BROKER_SERVICE` is ignored rather than
//!   sending one route's version to another.
//!
//! Any route not adopted gets the client's own version, as before.

use std::sync::Mutex;

use crate::core::EnvKey;

static ADOPTED_ROUTE: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The package version this soldr's own daemon route admits.
pub(crate) fn own_version() -> &'static str {
    crate::daemon::backend_handle_adoption::SOLDR_DAEMON_SERVICE_VERSION
}

/// Record that `service` is another version's root owner whose route admits
/// `version`, for the dials this process makes itself.
pub(crate) fn remember_adopted_route(service: &str, version: &str) {
    if let Ok(mut slot) = ADOPTED_ROUTE.lock() {
        *slot = Some((service.to_string(), version.to_string()));
    }
}

/// The `SOLDR_BROKER_WANTED_VERSION` value that hands an adopted route's
/// version to a child process.
pub(crate) fn env_value(service: &str, version: &str) -> String {
    format!("{service}@{version}")
}

/// The version `raw` (a `SOLDR_BROKER_WANTED_VERSION` value) names for
/// `service`, if it names that route.
fn version_from_env_value<'a>(raw: &'a str, service: &str) -> Option<&'a str> {
    let (named, version) = raw.rsplit_once('@')?;
    (named == service && !version.is_empty()).then_some(version)
}

/// The `wanted_version` a broker Hello for `service` sends.
pub(crate) fn wanted_version_for(service: &str) -> String {
    wanted_version_from(
        service,
        EnvKey::SoldrBrokerWantedVersion.var().ok().as_deref(),
    )
}

fn wanted_version_from(service: &str, env: Option<&str>) -> String {
    // RED stub (soldr#5210): every route is asked for this soldr's version.
    let _ = (
        adopted_version(service),
        env.map(|raw| version_from_env_value(raw, service)),
    );
    own_version().to_string()
}

fn adopted_version(service: &str) -> Option<String> {
    let slot = ADOPTED_ROUTE.lock().ok()?;
    let (adopted, version) = slot.as_ref()?;
    (adopted == service).then(|| version.clone())
}

/// Export `service` to a child command, with its version when this process
/// adopted it as another version's root owner. An own route clears any
/// inherited wanted version.
pub(crate) fn apply_route_env<C: crate::core::CommandEnvExt>(command: &mut C, service: &str) {
    command.env_key(EnvKey::SoldrBrokerService, service);
    match adopted_version(service) {
        Some(version) => {
            command.env_key(
                EnvKey::SoldrBrokerWantedVersion,
                env_value(service, &version),
            );
        }
        None => {
            command.env_remove_key(EnvKey::SoldrBrokerWantedVersion);
        }
    }
}

/// [`apply_route_env`] for this process's own environment, which every later
/// child inherits.
pub(crate) fn set_process_route_env(service: &str) {
    EnvKey::SoldrBrokerService.set_var(service);
    match adopted_version(service) {
        Some(version) => EnvKey::SoldrBrokerWantedVersion.set_var(env_value(service, &version)),
        None => EnvKey::SoldrBrokerWantedVersion.remove_var(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A route nothing adopted asks for this soldr's own version.
    #[test]
    fn own_route_wants_own_version() {
        assert_eq!(
            wanted_version_from("soldr-daemon-own-5210", None),
            own_version()
        );
    }

    /// soldr#5210: a compiler re-entry of a newer soldr (0.9.69-style) under a
    /// front door that adopted an older owner (0.9.68-style) asks the owner's
    /// route for the owner's version.
    #[test]
    fn env_pair_hands_child_the_older_owner_version() {
        let raw = env_value("soldr-daemon-owner-a-5210", "0.9.68+patch.afb40697c387");
        assert_eq!(
            wanted_version_from("soldr-daemon-owner-a-5210", Some(&raw)),
            "0.9.68+patch.afb40697c387"
        );
    }

    /// The other direction: an older client adopting a newer owner.
    #[test]
    fn env_pair_hands_child_the_newer_owner_version() {
        let raw = env_value("soldr-daemon-owner-b-5210", "99.0.0");
        assert_eq!(
            wanted_version_from("soldr-daemon-owner-b-5210", Some(&raw)),
            "99.0.0"
        );
    }

    /// A stale value for a different route never leaks onto another route.
    #[test]
    fn env_pair_for_another_route_is_ignored() {
        let raw = env_value("soldr-daemon-stale-5210", "0.9.68");
        assert_eq!(
            wanted_version_from("soldr-daemon-fresh-5210", Some(&raw)),
            own_version()
        );
        assert_eq!(
            wanted_version_from("soldr-daemon-fresh-5210", Some("garbage")),
            own_version()
        );
    }

    /// The front door's own dials (prewarm, cook) see its adoption.
    #[test]
    fn remembered_adoption_applies_to_in_process_dials() {
        remember_adopted_route("soldr-daemon-remembered-5210", "0.9.68");
        assert_eq!(
            wanted_version_from("soldr-daemon-remembered-5210", None),
            "0.9.68"
        );
        assert_eq!(
            wanted_version_from("soldr-daemon-not-remembered-5210", None),
            own_version()
        );
    }
}
