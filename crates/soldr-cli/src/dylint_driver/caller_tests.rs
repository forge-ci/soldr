//! A caller's driver directory is read, never written (soldr#6026).
//!
//! Every test uses its own temporary soldr root and driver directories.

use super::*;
use crate::core::SoldrError;
use crate::dylint_driver::{apply_dylint_driver_path_for_plan, ensure_prebuilt_driver_in};
use crate::toolchain_dir_name::effective_command_env;
use crate::{EnvVarGuard, TEST_PROCESS_ENV_LOCK as ENV_LOCK};

fn is_windows() -> bool {
    crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
}

fn write_driver(dir: &Path, version: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let driver = dir.join("dylint-driver");
    std::fs::write(
        &driver,
        format!("#!/bin/sh\n# DYLINT_SOLDR_CLIPPY\necho 'dylint-driver {version}'\n"),
    )
    .unwrap();
    crate::platform::fs::permissions::make_executable(&driver).unwrap();
}

/// Every path below `dir` with its content and modification time.
fn snapshot(dir: &Path) -> Vec<(NormalizedPath, Option<Vec<u8>>, std::time::SystemTime)> {
    let mut found = Vec::new();
    let mut pending = vec![NormalizedPath::new(dir)];
    while let Some(path) = pending.pop() {
        let meta = std::fs::metadata(&path).unwrap();
        let bytes = meta.is_file().then(|| std::fs::read(&path).unwrap());
        if meta.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| NormalizedPath::new(entry.unwrap().path())),
            );
        }
        found.push((path, bytes, meta.modified().unwrap()));
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

fn set_read_only(dir: &Path, read_only: bool) {
    for (path, _, _) in snapshot(dir) {
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(read_only);
        std::fs::set_permissions(&path, permissions).unwrap();
    }
}

/// A private soldr root, a caller directory, and a local tool store that
/// serves soldr's own driver, so no test needs the network.
struct Fixture {
    temp: kernal_api::fs::TemporaryDirectory,
    paths: SoldrPaths,
    plan: DylintToolchainPlan,
    version: DylintDriverVersion,
    _env: Vec<EnvVarGuard>,
}

impl Fixture {
    fn new() -> Self {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let nightly = crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
        let host = crate::core::TargetTriple::host().unwrap().triple();
        let plan = DylintToolchainPlan::identity(
            format!("{nightly}-{host}"),
            "1.101.0-nightly".into(),
            "0123456789abcdef".into(),
        );
        let root = temp.path().join("soldr");
        let rustc = temp.path().join("toolchain/bin/rustc");
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, b"").unwrap();
        let env = vec![
            EnvVarGuard::set(EnvKey::SoldrCacheDir, &root),
            EnvVarGuard::set(EnvKey::SoldrTestRustcBin, &rustc),
            EnvVarGuard::set(EnvKey::SoldrToolchainLower, temp.path().join("store")),
            EnvVarGuard::set(EnvKey::SoldrManifestDisable, "1"),
            EnvVarGuard::remove(EnvKey::DylintDriverPath),
            EnvVarGuard::remove(EnvKey::DylintHome),
        ];
        let version = DylintDriverVersion::pinned().unwrap();
        write_driver(
            &temp
                .path()
                .join(format!("store/dylint-driver-{version}-{nightly}")),
            &version.to_string(),
        );
        Self {
            paths: SoldrPaths::with_root(root),
            temp,
            plan,
            version,
            _env: env,
        }
    }

    fn caller_drivers(&self) -> NormalizedPath {
        NormalizedPath::new(self.temp.path()).join("caller/drivers")
    }

    fn put_caller_driver(&self, version: &str) {
        write_driver(
            self.caller_drivers().join(&self.plan.channel).as_path(),
            version,
        );
    }

    fn ensure(&self) -> Result<(), SoldrError> {
        kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ensure_prebuilt_driver_in(
                &self.plan,
                self.temp.path(),
                &self.paths,
            ))
    }

    /// The driver a prepared cargo-dylint command finds.
    fn command_driver(&self) -> (std::process::Command, NormalizedPath) {
        let mut command = std::process::Command::new("cargo-dylint");
        command.env_key(EnvKey::SoldrDylintToolchain, &self.plan.channel);
        apply_dylint_driver_path_for_plan(&mut command, &self.plan);
        assert_eq!(
            effective_command_env(&command, EnvKey::DylintDriverPath),
            None,
            "cargo-dylint warns about DYLINT_DRIVER_PATH (soldr#5437)"
        );
        let home = effective_command_env(&command, EnvKey::DylintHome).expect("DYLINT_HOME");
        let driver = NormalizedPath::new(home)
            .join("drivers")
            .join(&self.plan.channel)
            .join("dylint-driver");
        (command, NormalizedPath::try_canonicalize(driver).unwrap())
    }

    fn owned_driver(&self) -> NormalizedPath {
        NormalizedPath::try_canonicalize(
            driver_root(&self.paths, self.version)
                .toolchain_dir(&self.plan.channel)
                .join("dylint-driver"),
        )
        .unwrap()
    }
}

/// The two ways to name `caller/drivers`.
fn point_at(variable: EnvKey, drivers: &NormalizedPath) -> EnvVarGuard {
    if variable == EnvKey::DylintHome {
        return EnvVarGuard::set(variable, drivers.as_path().parent().unwrap());
    }
    EnvVarGuard::set(variable, drivers.as_path())
}

const VARIABLES: [EnvKey; 2] = [EnvKey::DylintDriverPath, EnvKey::DylintHome];

#[test]
fn a_mismatched_caller_directory_is_left_unchanged() {
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    for variable in VARIABLES {
        for read_only in [false, true] {
            let fixture = Fixture::new();
            fixture.put_caller_driver("6.6.0");
            let caller = fixture.caller_drivers();
            let _named = point_at(variable, &caller);
            set_read_only(caller.as_path(), read_only);
            let before = snapshot(caller.as_path());

            let ensured = fixture.ensure();
            let (mut command, driver) = fixture.command_driver();
            let after = snapshot(caller.as_path());
            set_read_only(caller.as_path(), false);

            ensured.unwrap();
            assert!(before == after, "{} was written to", variable.name());
            assert_eq!(driver, fixture.owned_driver());
            crate::clippy_in_dylint::apply_to_command(
                &mut command,
                &crate::clippy_in_dylint::LibraryScope::Everything,
                fixture.version,
            )
            .expect("the combined pass checks soldr's driver, not the caller's");
        }
    }
}

#[test]
fn an_empty_or_missing_caller_directory_is_not_filled() {
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    for variable in VARIABLES {
        let fixture = Fixture::new();
        let caller = fixture.caller_drivers();
        let _named = point_at(variable, &caller);
        fixture.ensure().unwrap();
        assert_eq!(fixture.command_driver().1, fixture.owned_driver());
        assert!(!caller.as_path().exists());
    }
}

#[test]
fn a_matching_caller_driver_is_used_where_it_is() {
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    for variable in VARIABLES {
        for read_only in [false, true] {
            let fixture = Fixture::new();
            fixture.put_caller_driver(&fixture.version.to_string());
            let caller = fixture.caller_drivers();
            let _named = point_at(variable, &caller);
            set_read_only(caller.as_path(), read_only);
            let before = snapshot(caller.as_path());

            let ensured = fixture.ensure();
            let (command, driver) = fixture.command_driver();
            let after = snapshot(caller.as_path());
            set_read_only(caller.as_path(), false);

            ensured.unwrap();
            assert!(before == after, "no probe cache in the caller's directory");
            let channel_dir = caller.join(&fixture.plan.channel);
            assert_eq!(
                driver,
                NormalizedPath::try_canonicalize(channel_dir.join("dylint-driver")).unwrap()
            );
            assert!(!driver_root(&fixture.paths, fixture.version).path().exists());

            // A toolchain the caller has no driver for is created in soldr's
            // home, and `dylint_testing` finds the bare channel there.
            let home = effective_command_env(&command, EnvKey::DylintHome).unwrap();
            let drivers = NormalizedPath::new(home).join("drivers");
            std::fs::create_dir_all(drivers.join("nightly-2026-01-01")).unwrap();
            assert!(drivers
                .join(crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY)
                .join("dylint-driver")
                .as_path()
                .is_file());
            assert!(before == snapshot(caller.as_path()));

            // A nested soldr inherits the links and settles on the same home.
            let inherited = effective_command_env(&command, EnvKey::DylintHome).unwrap();
            let _unset = EnvVarGuard::remove(EnvKey::DylintDriverPath);
            let _home = EnvVarGuard::set(EnvKey::DylintHome, &inherited);
            let (nested, _) = fixture.command_driver();
            assert_eq!(
                effective_command_env(&nested, EnvKey::DylintHome),
                Some(inherited)
            );
        }
    }
}

#[test]
fn the_combined_pass_refuses_a_matching_caller_driver_without_clippy() {
    if is_windows() {
        return;
    }
    let _g = ENV_LOCK.lock();
    let fixture = Fixture::new();
    fixture.put_caller_driver(&fixture.version.to_string());
    let caller = fixture.caller_drivers();
    let driver = caller.join(&fixture.plan.channel).join("dylint-driver");
    std::fs::write(
        &driver,
        format!("#!/bin/sh\necho 'dylint-driver {}'\n", fixture.version),
    )
    .unwrap();
    // Soldr's own driver has Clippy, but it is not the one that would run.
    write_driver(
        &driver_root(&fixture.paths, fixture.version).toolchain_dir(&fixture.plan.channel),
        &fixture.version.to_string(),
    );
    let _named = point_at(EnvKey::DylintDriverPath, &caller);
    fixture.ensure().unwrap();
    let (mut command, _) = fixture.command_driver();
    let error = crate::clippy_in_dylint::apply_to_command(
        &mut command,
        &crate::clippy_in_dylint::LibraryScope::Everything,
        fixture.version,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("does not contain Clippy"), "{error}");
    assert!(
        error.contains(&caller.to_string()),
        "names the caller: {error}"
    );
}

#[test]
fn soldrs_own_directory_is_not_a_callers() {
    let _g = ENV_LOCK.lock();
    let fixture = Fixture::new();
    let owned = driver_root(&fixture.paths, fixture.version);
    let _named = EnvVarGuard::set(EnvKey::DylintDriverPath, owned.path());
    assert!(CallerDrivers::from_env(&fixture.paths, fixture.version).is_none());

    let other = DylintDriverVersion::new(6, 6, 0);
    let caller = CallerDrivers::from_env(&fixture.paths, other).expect("another version's");
    let notice = caller.not_used_notice(&fixture.plan, other, &driver_root(&fixture.paths, other));
    assert!(
        notice.starts_with("soldr: DYLINT_DRIVER_PATH ("),
        "{notice}"
    );
    assert!(!notice.contains('\n'), "{notice}");
}
