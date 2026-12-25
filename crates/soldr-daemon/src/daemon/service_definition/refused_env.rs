//! Memory of the daemon env labels a running broker refused (soldr#5251).
//!
//! An older broker charges one of its three spawn attempts per 30 s for every
//! refusal, while each front door re-registers the route with the full label
//! set. Stripping one registration is therefore not enough: the refused key is
//! recorded beside the registrations and left out of later ones, until a newer
//! broker starts and clears the record.

use super::*;

const RECORD_FILE: &str = "refused-daemon-env";
/// Recorded when a second distinct key is refused: the broker is old enough
/// that probing key by key would spend its whole spawn budget, so every
/// optional key is left out.
const ALL_OPTIONAL: &str = "*";

fn recorded(service_root: &Path) -> Vec<String> {
    std::fs::read_to_string(service_root.join(RECORD_FILE))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

pub(super) fn is_refused(service_root: &Path, key: &str) -> bool {
    recorded(service_root)
        .iter()
        .any(|item| item == key || item == ALL_OPTIONAL)
}

/// Best effort: an unwritable record only means the key is refused again.
pub(super) fn remember(service_root: &Path, key: &str) {
    let mut keys = recorded(service_root);
    if keys.iter().any(|item| item == key || item == ALL_OPTIONAL) {
        return;
    }
    let next = if keys.is_empty() { key } else { ALL_OPTIONAL };
    keys.push(next.to_owned());
    if let Err(error) = std::fs::write(service_root.join(RECORD_FILE), keys.join("\n")) {
        eprintln!("soldr: warning: could not record refused daemon env key {key}: {error}");
    }
}

/// Drop every optional label the running broker is known to refuse.
pub(super) fn omit_refused(service_root: &Path, definition: &mut ServiceDefinition) {
    let keys = recorded(service_root);
    if keys.is_empty() {
        return;
    }
    let all = keys.iter().any(|item| item == ALL_OPTIONAL);
    definition
        .labels
        .retain(|label, _| match DaemonEnvLabel::parse_label(label) {
            Some(Ok(DaemonEnvLabel::Optional(name))) => !all && !keys.contains(&name),
            _ => true,
        });
}

/// A starting broker knows every key this soldr sends, or will refuse it anew.
pub fn forget_refused_daemon_env_keys(service_root: &Path) {
    match std::fs::remove_file(service_root.join(RECORD_FILE)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!("soldr: warning: could not clear refused daemon env keys: {error}");
        }
    }
}
