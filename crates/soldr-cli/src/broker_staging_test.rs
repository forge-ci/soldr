//! Debug-only synchronization for staging lease regression tests.

use std::time::{Duration, Instant};

pub(super) fn pause_after_sync() {
    let Some(delay) = crate::core::EnvKey::SoldrTestBrokerPostSyncPauseMs
        .var()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return;
    };
    if let Some(ready) = crate::core::EnvKey::SoldrTestBrokerPostSyncReady.get_os() {
        let _ = std::fs::write(ready, b"ready");
    }
    if let Some(resume) = crate::core::EnvKey::SoldrTestBrokerPostSyncResume.get_os() {
        let deadline = Instant::now() + Duration::from_millis(delay);
        while !std::path::Path::new(&resume).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    } else {
        std::thread::sleep(Duration::from_millis(delay));
    }
    if let Some(marker) = crate::core::EnvKey::SoldrTestBrokerPostSyncMarker.get_os() {
        let _ = std::fs::write(marker, b"completed");
    }
}

pub(super) fn note_publication() {
    if let Some(marker) = crate::core::EnvKey::SoldrTestBrokerPublishedMarker.get_os() {
        let _ = std::fs::write(marker, b"published");
    }
}
