//! Reuse of a daemon the broker has already verified (soldr#6053).

use running_process::broker::protocol::Hello;
use running_process::broker::server::{BrokerInstanceKey, HelloHandler};

use super::BrokerState;

impl BrokerState {
    /// The route's registered daemon, if that verified process still runs.
    ///
    /// `HelloRouter` looks it up by the hash of the installed file, which an
    /// upgrade replaces while the daemon keeps serving. Every request then
    /// missed, and all but one were refused while that one re-verified the
    /// daemon (soldr#6053). The route's own image hash does not change.
    pub(super) fn live_verified_backend(&self, hello: &Hello) -> Option<HelloHandler> {
        let definition = self.loader.lookup_or_reload(&hello.service_name).ok()?;
        let instance = BrokerInstanceKey::from_service_definition(&definition).ok()?;
        let image_hash = definition
            .labels
            .get(crate::daemon::backend_handle_adoption::SOLDR_DAEMON_IMAGE_HASH_LABEL)?
            .to_ascii_lowercase();
        let backend = {
            let mut registry = crate::broker_reaper::lock_registry(&self.registry);
            registry.prune_stale();
            registry.registered_backend_for(
                &instance,
                &definition,
                &hello.wanted_version,
                &image_hash,
            )?
        };
        // The handler still checks the Hello and the route's version policy.
        HelloHandler::new().with_backend(backend).ok()
    }
}
