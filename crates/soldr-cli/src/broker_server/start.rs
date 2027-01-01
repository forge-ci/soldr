//! Starts the broker on its own thread.

use super::serve_on_runtime_thread;
use std::io;

#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)] // broker lifetime
pub(crate) fn serve(endpoint: &crate::broker_identity::ResolvedBrokerEndpoint) -> io::Result<()> {
    let endpoint = endpoint.clone();
    std::thread::Builder::new()
        .name("soldr-broker-main".into())
        .spawn(move || serve_on_runtime_thread(&endpoint))
        .map_err(|error| {
            io::Error::other(format!("could not spawn broker runtime thread: {error}"))
        })?
        .join()
        .map_err(|_| io::Error::other("broker runtime thread panicked"))?
}
