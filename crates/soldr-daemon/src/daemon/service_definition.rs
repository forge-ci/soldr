//! `running-process` **v2** service-definition support for soldr-daemon.
//!
//! soldr adopts the running-process v2 broker (soldr#1495). This module
//! writes the soldr-daemon `.servicedef.v2` file the v2 broker reads to
//! discover the daemon, its `per_version_binary_dir` allow-list root,
//! and its version policy (`min_version` + `version_allow_list`). The v2
//! adoption is mandatory: there is no direct daemon-acquisition lane, opt-in
//! switch, or client-owned placement path.

use crate::daemon::backend_handle_adoption::{
    broker_route_identity, SOLDR_DAEMON_IMAGE_HASH_LABEL, SOLDR_DAEMON_SERVICE_VERSION,
};
use running_process::broker::protocol_v2::{
    service_definition_dir_v2, service_definition_path_v2, BrokerIsolation, ServiceDefinition,
    ServiceDefinitionBuilder, ServiceDefinitionLoader,
};
use std::io;
use std::path::{Path, PathBuf};

pub const SOLDR_ROOT_SERVICE_LABEL: &str = "soldr-root";
pub const SOLDR_DAEMON_ENV_LABEL_PREFIX: &str = "soldr-env:";

/// Mandatory daemon environment variables embedded in every `.servicedef.v2`
/// that must never be stripped for broker skew compatibility (soldr#5106 /
/// soldr#5136).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MandatoryDaemonEnvKey {
    BrokerService,
    DaemonImageSource,
}

impl MandatoryDaemonEnvKey {
    #[must_use]
    pub const fn env_name(self) -> &'static str {
        match self {
            Self::BrokerService => {
                crate::daemon::backend_handle_adoption::SOLDR_BROKER_SERVICE_ENV_VAR
            }
            Self::DaemonImageSource => crate::zccache_embedded::SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR,
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case(Self::BrokerService.env_name()) {
            Some(Self::BrokerService)
        } else if name.eq_ignore_ascii_case(Self::DaemonImageSource.env_name()) {
            Some(Self::DaemonImageSource)
        } else {
            None
        }
    }
}

/// Typed representation of a `soldr-env:<KEY>` service definition label
/// distinguishing mandatory route-identity keys from optional forwarded keys
/// (soldr#5106 / soldr#5136).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DaemonEnvLabel {
    Mandatory(MandatoryDaemonEnvKey),
    Optional(String),
}

impl DaemonEnvLabel {
    /// Construct a validated [`DaemonEnvLabel`] from an environment variable name.
    pub fn from_env_name(name: &str) -> io::Result<Self> {
        if name.is_empty()
            || !crate::daemon::lifecycle::forwarded_env_name(std::ffi::OsStr::new(name))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid daemon environment label \"{SOLDR_DAEMON_ENV_LABEL_PREFIX}{name}\""
                ),
            ));
        }
        if let Some(mandatory) = MandatoryDaemonEnvKey::parse(name) {
            Ok(Self::Mandatory(mandatory))
        } else {
            Ok(Self::Optional(name.to_owned()))
        }
    }

    /// Parse a raw `.servicedef.v2` label key (`soldr-env:<KEY>`). Returns
    /// `None` for non-env labels.
    pub fn parse_label(label: &str) -> Option<io::Result<Self>> {
        let name = label.strip_prefix(SOLDR_DAEMON_ENV_LABEL_PREFIX)?;
        Some(Self::from_env_name(name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid daemon environment label {label:?}"),
            )
        }))
    }

    /// Parse a skewed broker's `invalid daemon environment label "soldr-env:<KEY>"`
    /// refusal into a typed [`DaemonEnvLabel`].
    #[must_use]
    pub fn parse_refused(reason: &str) -> Option<Self> {
        let key = extract_refused_env_key(reason)?;
        Self::from_env_name(key).ok()
    }

    #[must_use]
    pub fn env_name(&self) -> &str {
        match self {
            Self::Mandatory(key) => key.env_name(),
            Self::Optional(name) => name.as_str(),
        }
    }

    #[must_use]
    pub fn label_key(&self) -> String {
        format!("{SOLDR_DAEMON_ENV_LABEL_PREFIX}{}", self.env_name())
    }

    #[must_use]
    pub const fn is_mandatory(&self) -> bool {
        matches!(self, Self::Mandatory(_))
    }
}

/// Stable, user-scoped storage owned by the singleton broker rather than by
/// any daemon route.  Daemon images are content/version addressed below this
/// root and can therefore be shared by distinct `SOLDR_CACHE_DIR` partitions;
/// daemon state and sockets remain rooted in each route's [`SoldrPaths`].
pub fn broker_owned_paths() -> crate::core::SoldrPaths {
    let services = service_definition_dir_v2();
    let owner = services.parent().unwrap_or(&services);
    crate::core::SoldrPaths::with_root(owner.join("soldr-broker"))
}

/// Work intentionally left out of the v2 adoption slice, tracked under
/// soldr#1495 Workstream B: the broker-owned `UpgradeDaemon` graceful
/// handoff cannot land until running-process ships the singleton-mode
/// Phase 4b machinery (the v2 adopt path is a stub today).
pub const SOLDR_DAEMON_SERVICE_DEF_DEFERRED: &[&str] = &[
    "broker-owned UpgradeDaemon singleton handoff (upstream Phase 4b)",
    "broker-mediated backend routing once adopt returns a real endpoint",
];

#[derive(Debug, Clone)]
pub struct InstalledServiceDefinition {
    pub path: PathBuf,
    pub definition: ServiceDefinition,
}

pub(crate) fn sibling_daemon_binary(current: &Path) -> PathBuf {
    let stem =
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            "soldr-daemon.exe"
        } else {
            "soldr-daemon"
        };
    current
        .parent()
        .map(|p| p.join(stem))
        .unwrap_or_else(|| PathBuf::from(stem))
}

pub(crate) fn default_daemon_binary() -> io::Result<PathBuf> {
    let current = std::env::current_exe()?;
    Ok(sibling_daemon_binary(&current))
}

pub(crate) fn soldr_daemon_service_definition_for_paths(
    paths: &crate::core::SoldrPaths,
    daemon_binary: &Path,
) -> io::Result<ServiceDefinition> {
    let binary = std::fs::canonicalize(daemon_binary)?;
    let binary_dir = binary.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "soldr-daemon binary path has no parent directory",
        )
    })?;

    let route = broker_route_identity(paths, &binary)?;
    let root = paths.root.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Soldr root is not valid Unicode and cannot be routed by the broker",
        )
    })?;
    let service_name = route.service_name.clone();
    let mut definition =
        ServiceDefinitionBuilder::shared_broker(route.service_name, binary.display().to_string())
            .per_version_binary_dir(binary_dir.display().to_string())
            .min_version(SOLDR_DAEMON_SERVICE_VERSION)
            .version_allow_list([SOLDR_DAEMON_SERVICE_VERSION])
            .label(SOLDR_ROOT_SERVICE_LABEL, root)
            .label(SOLDR_DAEMON_IMAGE_HASH_LABEL, route.image_hash)
            .label("vendor", "zackees")
            .label("package", "soldr")
            .label("running-process-tracker", "zackees/soldr#1495")
            .build();
    add_daemon_env_labels(
        &mut definition,
        crate::daemon::lifecycle::forwarded_soldr_env(),
    )?;
    // soldr#3374: the daemon keys its per-generation route claim by this
    // name, and so does every front door reading it. Pin the route's own
    // name rather than whatever the registering process happened to export
    // (often nothing yet, or a different generation's route).
    add_daemon_env_labels(
        &mut definition,
        [(
            crate::daemon::backend_handle_adoption::SOLDR_BROKER_SERVICE_ENV_VAR.into(),
            service_name.into(),
        )],
    )?;
    // soldr#3882: the daemon adopts only an idle store its own image
    // lineage left behind, never another soldr's (CI's bootstrap store).
    // soldr#4619: the lineage is relative to the runner's slot directories,
    // so a store recorded in one Dell slot is adopted in another.
    add_daemon_env_labels(
        &mut definition,
        [(
            crate::zccache_embedded::SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR.into(),
            crate::zccache_embedded::image_lineage_from_env(&binary).into(),
        )],
    )?;

    debug_assert_eq!(definition.isolation, BrokerIsolation::SharedBroker as i32);
    Ok(definition)
}

fn add_daemon_env_labels(
    definition: &mut ServiceDefinition,
    env: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> io::Result<()> {
    for (name, value) in env {
        let name = name.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "daemon environment variable name is not valid Unicode",
            )
        })?;
        let value = value.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("daemon environment value for {name} is not valid Unicode"),
            )
        })?;
        definition
            .labels
            .insert(format!("{SOLDR_DAEMON_ENV_LABEL_PREFIX}{name}"), value);
    }
    Ok(())
}

pub fn daemon_env_from_service_definition(
    definition: &ServiceDefinition,
) -> io::Result<Vec<(std::ffi::OsString, std::ffi::OsString)>> {
    daemon_env_from_labels(&definition.labels)
}

pub fn daemon_env_from_labels(
    labels: &std::collections::HashMap<String, String>,
) -> io::Result<Vec<(std::ffi::OsString, std::ffi::OsString)>> {
    let mut env = Vec::new();
    for (label, value) in labels {
        let Some(parsed) = DaemonEnvLabel::parse_label(label) else {
            continue;
        };
        let parsed = parsed?;
        env.push((parsed.env_name().into(), value.into()));
    }
    Ok(env)
}

mod refused_env;
pub use refused_env::forget_refused_daemon_env_keys;

fn servicedef_io_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

fn extract_refused_env_key(reason: &str) -> Option<&str> {
    const MARKER: &str = "invalid daemon environment label \"soldr-env:";
    let rest = reason.split_once(MARKER)?.1;
    rest.split_once('"').map(|(key, _)| key)
}

/// Parse an older broker's `invalid daemon environment label "soldr-env:<KEY>"`
/// refusal and return `<KEY>` when it is an optional forwarded daemon env key
/// that can be safely omitted for backward compatibility with a skewed broker.
pub fn parse_refused_daemon_env_label(reason: &str) -> Option<&str> {
    let key = extract_refused_env_key(reason)?;
    match DaemonEnvLabel::from_env_name(key).ok()? {
        DaemonEnvLabel::Mandatory(_) => None,
        DaemonEnvLabel::Optional(_) => Some(key),
    }
}

/// Strip one broker-refused optional `soldr-env:<KEY>` label from an installed
/// `.servicedef.v2` file so a newer `soldr` can still route through an older
/// running broker that predates `<KEY>`. Returns `Ok(Some(key))` only when the
/// label was present and removed, preventing infinite retries.
pub fn strip_refused_daemon_env_label_in_dir(
    service_root: &Path,
    service_name: &str,
    reason: &str,
) -> io::Result<Option<String>> {
    let Some(label) = DaemonEnvLabel::parse_refused(reason) else {
        return Ok(None);
    };
    if label.is_mandatory() {
        return Ok(None);
    }
    let label_key = label.label_key();
    let key = label.env_name();
    let mut definition = ServiceDefinitionLoader::new(service_root)
        .load(service_name)
        .map_err(servicedef_io_error)?;
    if definition.labels.remove(&label_key).is_none() {
        return Ok(None);
    }
    write_service_definition_v2_atomic(service_root, &definition)?;
    refused_env::remember(service_root, key);
    Ok(Some(key.to_string()))
}

/// The package version the route `service_name` admits, from its installed
/// `.servicedef.v2` (soldr#5210). Every soldr route pins exactly one version
/// (`min_version` + a one-entry `version_allow_list`, above), so a client of
/// another version that adopts this route as the root owner must send it as
/// its Hello `wanted_version`. Returns `None` when the definition is missing,
/// unreadable, or pins no single version.
pub fn route_admitted_version(service_root: &Path, service_name: &str) -> Option<String> {
    let definition = ServiceDefinitionLoader::new(service_root)
        .load(service_name)
        .ok()?;
    match definition.version_allow_list.as_slice() {
        [only] if !only.is_empty() => Some(only.clone()),
        [] if !definition.min_version.is_empty() => Some(definition.min_version),
        _ => None,
    }
}

/// Default-root wrapper around [`strip_refused_daemon_env_label_in_dir`] for
/// broker client handshake loops. Logs once when an unsupported optional key
/// is stripped and returns `true` to signal an immediate redial.
pub fn strip_refused_daemon_env_label_default(service_name: &str, reason: &str) -> bool {
    let service_root = service_definition_dir_v2();
    match strip_refused_daemon_env_label_in_dir(&service_root, service_name, reason) {
        Ok(Some(key)) => {
            eprintln!(
                "soldr: warning: running broker predates daemon env key {key}; retrying route \
                 {service_name} without it (run `soldr broker remove` to upgrade the broker)"
            );
            true
        }
        // A concurrent wrapper stripped it first: redial all the same.
        Ok(None) => parse_refused_daemon_env_label(reason)
            .is_some_and(|key| refused_env::is_refused(&service_root, key)),
        Err(_) => false,
    }
}

pub fn install_default_service_definition() -> io::Result<InstalledServiceDefinition> {
    install_service_definition(&default_daemon_binary()?)
}

pub fn install_service_definition(daemon_binary: &Path) -> io::Result<InstalledServiceDefinition> {
    install_service_definition_to_dir(service_definition_dir_v2(), daemon_binary)
}

pub fn install_service_definition_to_dir(
    service_root: impl AsRef<Path>,
    daemon_binary: &Path,
) -> io::Result<InstalledServiceDefinition> {
    let paths = crate::core::SoldrPaths::new().map_err(|err| io::Error::other(err.to_string()))?;
    install_service_definition_to_dir_for_paths(service_root, &paths, daemon_binary)
}

pub fn install_service_definition_to_dir_for_paths(
    service_root: impl AsRef<Path>,
    paths: &crate::core::SoldrPaths,
    daemon_binary: &Path,
) -> io::Result<InstalledServiceDefinition> {
    let service_root = service_root.as_ref();
    let definition = soldr_daemon_service_definition_for_paths(paths, daemon_binary)?;
    register_service_definition(service_root, definition)
}

/// Publish one route registration into `service_root`.
fn register_service_definition(
    service_root: &Path,
    mut definition: ServiceDefinition,
) -> io::Result<InstalledServiceDefinition> {
    refused_env::omit_refused(service_root, &mut definition);
    // Creates the (privately-permissioned) dir, validates the service name,
    // and replaces the `.servicedef.v2` protobuf atomically (soldr#3172).
    let path = write_service_definition_v2_atomic(service_root, &definition)?;
    debug_assert_eq!(
        path,
        service_definition_path_v2(service_root, &definition.service_name)
            .expect("valid service name"),
    );
    Ok(InstalledServiceDefinition { path, definition })
}

/// Write one `.servicedef.v2` file so a concurrent reader never observes it
/// half-written (soldr#3172).
///
/// Every build front door re-registers the daemon, and upstream
/// `write_service_definition_v2` writes with `std::fs::write`, which truncates
/// the live file before refilling it. The broker loads that same file for the
/// other `soldr ci-test` stages running in parallel, and a load landing between
/// the truncate and the write decodes zero bytes as a definition named `""`:
/// `service-definition requested "soldr-daemon-<hash>" but file declares ""`,
/// answered with `retry_after_ms=0`, so the stage fails outright.
///
/// Upstream's directory and name validation are kept. An identical file is
/// left alone, which is the common case for a re-registration; anything else is
/// written to a hidden temp file in the same directory and renamed over the
/// original, so readers see the old bytes or the new ones and never neither.
/// The temp name lacks the `.servicedef.v2` extension, so a scan ignores it.
fn write_service_definition_v2_atomic(
    root: &Path,
    definition: &ServiceDefinition,
) -> io::Result<PathBuf> {
    use prost::Message as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

    running_process::broker::server::ensure_service_definition_dir(root)
        .map_err(servicedef_io_error)?;
    let path =
        service_definition_path_v2(root, &definition.service_name).map_err(servicedef_io_error)?;
    let bytes = definition.encode_to_vec();
    if std::fs::read(&path).is_ok_and(|existing| existing == bytes) {
        // soldr#3251: an unchanged re-registration still renews it. The broker
        // reclaims registrations nobody has renewed within its protection
        // window, so a front door re-registering a daemon right before asking
        // for it must not look abandoned. Best effort: an unrenewable
        // registration can only be reclaimed early, and the next
        // re-registration writes it back.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(std::time::SystemTime::now()));
        return Ok(path);
    }
    let temp = root.join(format!(
        ".{}.{}-{}.tmp",
        definition.service_name,
        std::process::id(),
        TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temp, &bytes)?;
    if let Err(error) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(path)
}

/// Build the soldr-daemon v2 `SHARED_BROKER` service definition using the
/// ambient `SoldrPaths`.
#[cfg(test)]
pub(crate) fn soldr_daemon_service_definition(
    daemon_binary: &Path,
) -> io::Result<ServiceDefinition> {
    let paths = crate::core::SoldrPaths::new().map_err(|err| io::Error::other(err.to_string()))?;
    soldr_daemon_service_definition_for_paths(&paths, daemon_binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::TemporaryDirectory as TempDir;
    use running_process::broker::protocol_v2::ServiceDefinitionLoader;

    fn fake_daemon_binary(root: &Path) -> PathBuf {
        let binary = root.join(
            if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
                "soldr-daemon.exe"
            } else {
                "soldr-daemon"
            },
        );
        std::fs::write(&binary, b"stub").expect("fake daemon binary");
        binary
    }

    #[test]
    fn service_definition_declares_soldr_daemon_shared_broker() {
        let temp = TempDir::new().expect("tempdir");
        let daemon = fake_daemon_binary(temp.path());

        let definition = soldr_daemon_service_definition(&daemon).expect("definition");

        assert!(definition.service_name.starts_with("soldr-daemon-"));
        assert_eq!(definition.isolation, BrokerIsolation::SharedBroker as i32);
        assert_eq!(definition.min_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(definition.version_allow_list, [env!("CARGO_PKG_VERSION")]);
        assert_eq!(
            definition.labels.get("package").map(String::as_str),
            Some("soldr"),
        );
        assert!(definition.labels.contains_key(SOLDR_ROOT_SERVICE_LABEL));
    }

    /// soldr#5210: another version's root-owner route is asked for the
    /// version its servicedef pins, read back from disk, for owners that
    /// predate `StatusInfo::package_version`.
    #[test]
    fn route_admitted_version_reads_the_pinned_version_back() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let definition =
            ServiceDefinitionBuilder::shared_broker("soldr-daemon-owner-5210", "/bin/d")
                .min_version("0.9.68+patch.afb40697c387")
                .version_allow_list(["0.9.68+patch.afb40697c387"])
                .build();
        write_service_definition_v2_atomic(&service_root, &definition).expect("write");
        assert_eq!(
            route_admitted_version(&service_root, "soldr-daemon-owner-5210").as_deref(),
            Some("0.9.68+patch.afb40697c387"),
        );
        assert_eq!(
            route_admitted_version(&service_root, "soldr-daemon-missing-5210"),
            None
        );
    }

    #[test]
    fn daemon_environment_is_owned_by_each_route_registration() {
        let mut definition = ServiceDefinitionBuilder::shared_broker("svc", "/bin/svc").build();
        add_daemon_env_labels(
            &mut definition,
            [
                ("SOLDR_JOBS".into(), "2".into()),
                ("ZCCACHE_STAGING_DIR".into(), "/tmp/staging".into()),
            ],
        )
        .expect("encode daemon env");

        let decoded = daemon_env_from_service_definition(&definition).expect("decode daemon env");
        assert!(decoded.contains(&("SOLDR_JOBS".into(), "2".into())));
        assert!(decoded.contains(&("ZCCACHE_STAGING_DIR".into(), "/tmp/staging".into())));
    }

    #[test]
    fn daemon_environment_labels_reject_unapproved_names() {
        let mut definition = ServiceDefinitionBuilder::shared_broker("svc", "/bin/svc").build();
        definition.labels.insert(
            format!("{SOLDR_DAEMON_ENV_LABEL_PREFIX}PATH"),
            "/untrusted".into(),
        );
        let err = daemon_env_from_service_definition(&definition)
            .expect_err("PATH must not cross the broker registration boundary");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn install_service_definition_writes_v2_loader_compatible_protobuf() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let daemon = fake_daemon_binary(temp.path());

        let installed = install_service_definition_to_dir(&service_root, &daemon)
            .expect("install service definition");

        // v2 files carry the `.servicedef.v2` extension.
        assert_eq!(
            installed.path,
            service_root.join(format!(
                "{}.servicedef.v2",
                installed.definition.service_name
            ))
        );
        let loaded = ServiceDefinitionLoader::new(&service_root)
            .load(&installed.definition.service_name)
            .expect("load service definition");
        assert_eq!(loaded, installed.definition);
    }

    /// soldr#3251: the broker reclaims registrations nobody has renewed within
    /// its protection window, so re-registering an unchanged definition, which
    /// skips the write, must still renew the registration's time.
    #[test]
    fn an_unchanged_reregistration_renews_the_registration_time() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let binary = fake_daemon_binary(temp.path());
        let definition = ServiceDefinitionBuilder::shared_broker(
            "soldr-daemon-renewal",
            binary.display().to_string(),
        )
        .build();
        let path = write_service_definition_v2_atomic(&service_root, &definition).expect("write");
        let aged = kernal_api::fs::FileTime::from_unix_time(1_000_000_000, 0);
        kernal_api::fs::set_file_mtime(&path, aged).expect("age the registration");
        let bytes_before = std::fs::read(&path).expect("read registration");

        let renewed =
            write_service_definition_v2_atomic(&service_root, &definition).expect("re-register");

        assert_eq!(renewed, path);
        assert_eq!(
            std::fs::read(&path).expect("read registration"),
            bytes_before,
            "an unchanged re-registration must not rewrite the definition"
        );
        let modified = kernal_api::fs::FileTime::from_last_modification_time(
            &std::fs::metadata(&path).expect("registration metadata"),
        );
        assert!(
            modified > aged,
            "an unchanged re-registration must renew the registration time"
        );
    }

    /// soldr#3172: a broker loading the definition while a front door
    /// re-registers it must never see an empty or partial file.
    #[test]
    fn a_concurrent_loader_never_reads_a_half_written_service_definition() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let binary = fake_daemon_binary(temp.path());
        let service_name = "soldr-daemon-servicedef-race";
        // Two definitions under one name, so every write really rewrites.
        let variant = |tag: &str| {
            let mut definition =
                ServiceDefinitionBuilder::shared_broker(service_name, binary.display().to_string())
                    .build();
            definition.labels.insert("variant".into(), tag.into());
            definition
        };
        let (first, second) = (variant("first"), variant("second"));
        write_service_definition_v2_atomic(&service_root, &first).expect("initial write");

        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let stop = Arc::clone(&stop);
            let service_root = service_root.clone();
            std::thread::spawn(move || {
                let loader = ServiceDefinitionLoader::new(&service_root);
                let (mut loads, mut failures) = (0usize, Vec::new());
                while !stop.load(Ordering::Relaxed) {
                    loads += 1;
                    if let Err(error) = loader.load(service_name) {
                        failures.push(error.to_string());
                    }
                }
                (loads, failures)
            })
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut writes = 0usize;
        while std::time::Instant::now() < deadline {
            let definition = if writes.is_multiple_of(2) {
                &second
            } else {
                &first
            };
            write_service_definition_v2_atomic(&service_root, definition).expect("rewrite");
            writes += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let (loads, failures) = reader.join().expect("reader thread");

        assert!(loads > 0 && writes > 0, "loads={loads} writes={writes}");
        assert!(
            failures.is_empty(),
            "{} of {loads} loads during {writes} rewrites saw a partial file; first: {}",
            failures.len(),
            failures[0]
        );
        // Every temp file was renamed into place: nothing is left beside it.
        let mut entries: Vec<String> = std::fs::read_dir(&service_root)
            .expect("read service root")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        entries.sort();
        assert_eq!(entries, [format!("{service_name}.servicedef.v2")]);
    }

    #[test]
    fn strip_refused_daemon_env_label_removes_optional_key_once_and_preserves_route_identity() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let binary = fake_daemon_binary(temp.path());
        let service_name = "soldr-daemon-skew-strip";
        let mut definition =
            ServiceDefinitionBuilder::shared_broker(service_name, binary.display().to_string())
                .build();
        add_daemon_env_labels(
            &mut definition,
            [
                ("SOLDR_JOBS".into(), "4".into()),
                ("ZCCACHE_STAGED_REFLINK_DIR".into(), "/opt/reflink".into()),
                (
                    crate::daemon::backend_handle_adoption::SOLDR_BROKER_SERVICE_ENV_VAR.into(),
                    service_name.into(),
                ),
            ],
        )
        .expect("encode env");
        write_service_definition_v2_atomic(&service_root, &definition).expect("write");

        let reason = "broker refused the daemon route: backend spawn failed: invalid daemon environment label \"soldr-env:ZCCACHE_STAGED_REFLINK_DIR\" (code=3, retry_after_ms=1000, details={})";
        let stripped = strip_refused_daemon_env_label_in_dir(&service_root, service_name, reason)
            .expect("strip optional label");
        assert_eq!(stripped.as_deref(), Some("ZCCACHE_STAGED_REFLINK_DIR"));

        let reloaded = ServiceDefinitionLoader::new(&service_root)
            .load(service_name)
            .expect("reload");
        assert!(!reloaded
            .labels
            .contains_key("soldr-env:ZCCACHE_STAGED_REFLINK_DIR"));
        assert_eq!(
            reloaded
                .labels
                .get("soldr-env:SOLDR_JOBS")
                .map(String::as_str),
            Some("4")
        );
        assert_eq!(
            reloaded
                .labels
                .get("soldr-env:SOLDR_BROKER_SERVICE")
                .map(String::as_str),
            Some(service_name)
        );

        // Second call is a no-op so retries always terminate.
        assert_eq!(
            strip_refused_daemon_env_label_in_dir(&service_root, service_name, reason)
                .expect("idempotent second strip"),
            None
        );

        // Core identity labels and unapproved names are never stripped.
        assert_eq!(
            parse_refused_daemon_env_label(
                "invalid daemon environment label \"soldr-env:SOLDR_BROKER_SERVICE\""
            ),
            None
        );
        assert_eq!(
            parse_refused_daemon_env_label(
                "invalid daemon environment label \"soldr-env:SOLDR_DAEMON_IMAGE_SOURCE\""
            ),
            None
        );
        assert_eq!(
            parse_refused_daemon_env_label("invalid daemon environment label \"soldr-env:PATH\""),
            None
        );
        assert_eq!(
            parse_refused_daemon_env_label("broker refused the daemon route: busy"),
            None
        );
    }

    /// soldr#5251: an older broker charges one of its three spawn attempts for
    /// each label refusal. A later front door must not send that key again, or
    /// ordinary re-registrations exhaust the budget and fail a compile.
    #[test]
    fn a_refused_key_stays_omitted_when_later_front_doors_re_register() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        let mut charged_attempts = 0;
        for service_name in ["soldr-daemon-a", "soldr-daemon-a", "soldr-daemon-b"] {
            register_service_definition(&service_root, skewed_definition(service_name))
                .expect("register");
            let sent = ServiceDefinitionLoader::new(&service_root)
                .load(service_name)
                .expect("broker load");
            if sent.labels.contains_key(REFLINK_LABEL) {
                charged_attempts += 1;
                strip_refused_daemon_env_label_in_dir(&service_root, service_name, REFUSAL)
                    .expect("strip");
            }
        }
        assert_eq!(charged_attempts, 1);

        // A starting (newer) broker forgets, so the key is forwarded again.
        forget_refused_daemon_env_keys(&service_root);
        register_service_definition(&service_root, skewed_definition("soldr-daemon-a"))
            .expect("register");
        let restored = ServiceDefinitionLoader::new(&service_root)
            .load("soldr-daemon-a")
            .expect("broker load");
        assert!(restored.labels.contains_key(REFLINK_LABEL));
    }

    /// soldr#5251: a broker old enough to refuse two keys would spend its last
    /// spawn attempt on a third, so every optional key is then left out.
    #[test]
    fn a_second_refused_key_drops_every_optional_key() {
        let temp = TempDir::new().expect("tempdir");
        let service_root = temp.path().join("services");
        register_service_definition(&service_root, skewed_definition("soldr-daemon-a"))
            .expect("register");
        for reason in [
            REFUSAL,
            &REFUSAL.replace("ZCCACHE_STAGED_REFLINK_DIR", "SOLDR_X"),
        ] {
            let key = parse_refused_daemon_env_label(reason).expect("optional key");
            refused_env::remember(&service_root, key);
        }
        let mut definition = skewed_definition("soldr-daemon-a");
        refused_env::omit_refused(&service_root, &mut definition);
        assert!(definition.labels.is_empty(), "{:?}", definition.labels);
    }

    const REFLINK_LABEL: &str = "soldr-env:ZCCACHE_STAGED_REFLINK_DIR";
    const REFUSAL: &str = "broker refused the daemon route: backend spawn failed: invalid daemon environment label \"soldr-env:ZCCACHE_STAGED_REFLINK_DIR\" (code=3, retry_after_ms=1000, details={})";

    fn skewed_definition(service_name: &str) -> ServiceDefinition {
        let mut definition =
            ServiceDefinitionBuilder::shared_broker(service_name, "/bin/soldr-daemon").build();
        add_daemon_env_labels(
            &mut definition,
            [
                ("SOLDR_JOBS".into(), "4".into()),
                ("ZCCACHE_STAGED_REFLINK_DIR".into(), "/opt/reflink".into()),
            ],
        )
        .expect("encode env");
        definition
    }

    #[test]
    fn deferred_items_document_upstream_gated_boundary() {
        // The v2 discovery + servicedef wiring is DONE (this slice); what
        // remains deferred is the upstream-gated broker-owned handoff.
        assert!(SOLDR_DAEMON_SERVICE_DEF_DEFERRED
            .iter()
            .any(|item| item.contains("UpgradeDaemon")));
        assert!(!SOLDR_DAEMON_SERVICE_DEF_DEFERRED
            .iter()
            .any(|item| item.contains("connect_to_backend wiring")));
    }
}
