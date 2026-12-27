//! Dead route endpoint socket reclamation for the broker reaper (soldr#3572).

use std::collections::BTreeSet;

/// Route endpoint sockets this broker owns: `d-<key>.{session,control,handoff}.sock`.
const ROUTE_ENDPOINT_SUFFIXES: [&str; 3] = [".session.sock", ".control.sock", ".handoff.sock"];

/// Remove endpoint sockets no live daemon is listening on (soldr#3572).
///
/// A broker route's three sockets live beside the broker executable, named
/// `d-<key>.{session,control,handoff}.sock`. A daemon that exits without
/// unlinking them leaves the filesystem nodes behind, and nothing else removes
/// them: `claim_control_endpoint_at` only reclaims a stale socket when a *new*
/// daemon lands on the *same* endpoint, and every route has its own. A
/// long-lived broker therefore accumulated one dead route per session forever
/// -- measured 1,725 routes on one host, 1,724 of them with no listener at all.
///
/// Liveness is decided by trying to connect, not by age: an endpoint whose
/// daemon is still up answers, and one whose daemon is gone refuses or is
/// absent. That makes the sweep safe to run alongside live routes, and means a
/// route that is merely old is never removed.
///
/// Returns the endpoint stems removed, for the log line and for tests.
pub(crate) fn reap_dead_route_endpoints(broker_dir: &std::path::Path) -> Vec<String> {
    /// True when something still answers on `path`. Liveness is a platform
    /// question, so it goes through the platform boundary rather than naming
    /// `std::os::unix` here.
    fn is_live(path: &std::path::Path) -> bool {
        crate::platform::ipc::connect::probe_accepts_connections(&path.to_string_lossy())
    }

    let Ok(entries) = std::fs::read_dir(broker_dir) else {
        return Vec::new();
    };
    let mut stems: BTreeSet<String> = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(text) = name.to_str() else { continue };
        // Only `d-<key>` plus a known route suffix, or that suffix plus its
        // `.bind.lock`. Never the broker's own `soldr-broker.sock`, the lease
        // files, or the logs that share this directory. Match the whole suffix
        // rather than splitting on the last dot: `.session.sock` contains one.
        // A route whose sockets are already gone is still found through its
        // bind locks, so its last trace is reclaimed rather than orphaned.
        let Some(stem) = ROUTE_ENDPOINT_SUFFIXES.iter().find_map(|suffix| {
            text.strip_suffix(suffix)
                .or_else(|| text.strip_suffix(&format!("{suffix}.bind.lock")))
        }) else {
            continue;
        };
        if !stem.starts_with("d-") || stem.contains('.') {
            continue;
        }
        stems.insert(stem.to_owned());
    }

    let mut removed = Vec::new();
    for stem in stems {
        // A route is dead only when *every* one of its sockets is dead. One
        // live socket means the daemon is still up, so the whole route stays.
        let paths: Vec<std::path::PathBuf> = ROUTE_ENDPOINT_SUFFIXES
            .iter()
            .map(|suffix| broker_dir.join(format!("{stem}{suffix}")))
            .collect();
        if paths.iter().any(|path| path.exists() && is_live(path)) {
            continue;
        }
        let mut all_gone = true;
        for path in &paths {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => all_gone = false,
            }
        }
        // The bind lock each endpoint claims beside itself outlives the socket
        // it guards: after the sockets go, these are the only thing left of the
        // route. Remove them on the same pass, or a dead route keeps one file
        // per endpoint forever (measured: 158 of them on one host).
        for suffix in ROUTE_ENDPOINT_SUFFIXES {
            let _ = std::fs::remove_file(broker_dir.join(format!("{stem}{suffix}.bind.lock")));
        }
        if all_gone {
            removed.push(stem);
        }
    }
    removed
}
