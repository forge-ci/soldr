//! API boundaries that must be rejected by the compiler (soldr#5300).
//!
//! These replace the `compile_fail` doctests. Each case compiles two snippets
//! with `soldr rustc --emit=metadata` against this build's dependencies.
//! A legal control proves the imports and compiler metadata are usable, and
//! the forbidden program, which must fail with exactly the expected error code.
//! A `compile_fail` doctest had no control and passed on any error.
//!
//! No extra crates are built: the only cost is the small `rustc` runs.

use soldr_daemon::core::{CommandEnvExt as _, EnvKey};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// The rlibs the snippets link against.
struct Externs {
    search: Vec<PathBuf>,
    target: Option<OsString>,
    daemon: PathBuf,
    platform: PathBuf,
}

fn read_dirs(directory: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
}

/// The directories holding dependency artifacts under a profile directory:
/// Cargo's per-unit `build/<package>/<hash>/out`, or the older `deps`.
fn artifact_dirs(profile: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = read_dirs(&profile.join("build"))
        .flat_map(|package| read_dirs(&package))
        .map(|unit| unit.join("out"))
        .filter(|out| out.is_dir())
        .collect();
    found.push(profile.join("deps"));
    found.retain(|directory| directory.is_dir());
    found
}

/// Rlibs for `krate`, newest first: the newest one is the build that reflects
/// the current source.
fn rlibs(directories: &[PathBuf], krate: &str) -> Vec<PathBuf> {
    let prefix = format!("lib{krate}-");
    let mut found: Vec<(SystemTime, PathBuf)> = directories
        .iter()
        .flat_map(|directory| read_dirs(directory))
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(".rlib")
        })
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .collect();
    found.sort();
    found.into_iter().rev().map(|(_, path)| path).collect()
}

fn discover() -> Externs {
    let exe = std::env::current_exe().expect("test executable path");
    // <root>[/<triple>]/<profile>/{deps|build/<package>/<hash>/out}/<test>
    let profile = exe
        .ancestors()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name == "build" || name == "deps")
        })
        .and_then(Path::parent)
        .expect("the test binary is inside a Cargo target directory");
    let mut search = artifact_dirs(profile);
    let local = search.clone();
    // With `--target`, proc macros live in the host profile directory,
    // <root>/<profile> next to <root>/<triple>/<profile>.
    let mut target = None;
    if let (Some(triple), Some(root)) = (profile.parent(), profile.parent().and_then(Path::parent))
    {
        let name = triple.file_name().unwrap_or_default();
        if name.to_string_lossy().matches('-').count() >= 2 {
            target = Some(name.to_os_string());
            search.extend(artifact_dirs(
                &root.join(profile.file_name().unwrap_or_default()),
            ));
        }
    }

    let daemon = rlibs(&local, "soldr_daemon")
        .into_iter()
        .next()
        .expect("no soldr_daemon rlib in the target directory");
    let mut externs = Externs {
        search,
        target,
        daemon,
        platform: PathBuf::new(),
    };

    // `soldr_platform` is private to the daemon, so a snippet names it
    // directly and must get the very build the daemon was compiled against.
    let probe = "use soldr_daemon::daemon::rss_ceiling::enforce_rss_ceiling;\n\
                 use soldr_platform::host::resources::PrivateAnonBytes;\n\
                 pub fn probe(a: PrivateAnonBytes, b: PrivateAnonBytes) -> bool {\n\
                     enforce_rss_ceiling(a, b)\n\
                 }\n";
    let mut failures = String::new();
    for candidate in rlibs(&local, "soldr_platform") {
        externs.platform = candidate;
        let output = rustc(&externs, "probe", probe);
        if output.status.success() {
            return externs;
        }
        failures.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    panic!(
        "no soldr_platform rlib matches {:?}:\n{failures}",
        externs.daemon
    );
}

fn externs() -> &'static Externs {
    static EXTERNS: OnceLock<Externs> = OnceLock::new();
    EXTERNS.get_or_init(discover)
}

fn rustc(externs: &Externs, name: &str, source: &str) -> Output {
    let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("compile_boundaries")
        .join(format!("{name}-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("create the output directory");

    let mut arguments: Vec<OsString> = [
        "--edition=2021",
        "--crate-type=lib",
        "--emit=metadata",
        "--crate-name=boundary",
        "--out-dir",
    ]
    .map(OsString::from)
    .to_vec();
    arguments.push(out_dir.clone().into_os_string());
    if let Some(target) = &externs.target {
        arguments.push("--target".into());
        arguments.push(target.clone());
    }
    for directory in &externs.search {
        let mut flag = OsString::from("dependency=");
        flag.push(directory);
        arguments.push("-L".into());
        arguments.push(flag);
    }
    for (krate, path) in [
        ("soldr_daemon", &externs.daemon),
        ("soldr_platform", &externs.platform),
    ] {
        let mut flag = OsString::from(format!("{krate}="));
        // Nightly can store only a stub in the rlib. Use the full metadata
        // from that exact build, never an unrelated check-only artifact.
        let metadata = path.with_extension("rmeta");
        flag.push(if metadata.is_file() { &metadata } else { path });
        arguments.push("--extern".into());
        arguments.push(flag);
    }
    let argfile = out_dir.join("rustc.args");
    let lines: Vec<String> = arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    std::fs::write(&argfile, lines.join("\n")).expect("write the rustc argfile");
    let mut at_argfile = OsString::from("@");
    at_argfile.push(&argfile);

    let snippet = out_dir.join("boundary.rs");
    std::fs::write(&snippet, source).expect("write the snippet");
    // This is a fresh compiler probe, not a wrapper callback from the outer Cargo.
    // Opt out of broker autospawn and cache routing via SOLDR_CACHE_ENABLED=0
    // so ephemeral 6-line `--emit=metadata` probes never spin up per-test
    // daemons under Nextest isolation (soldr#5692, soldr#5769).
    let mut command = Command::new("soldr");
    command
        .env_remove_key(EnvKey::InSoldrPid)
        .env_remove_key(EnvKey::InSoldrRole)
        .env_key(EnvKey::SoldrBrokerAutospawn, "0")
        .env_key(EnvKey::SoldrCacheEnabled, "0")
        .arg("rustc")
        .arg(at_argfile)
        .arg(snippet);
    let output = soldr_platform::wait::output_for(&mut command, Duration::from_secs(60));
    let _ = std::fs::remove_dir_all(&out_dir);
    output.expect("run soldr rustc")
}

/// `control` must compile and `forbidden` must be rejected with `code` only.
fn assert_boundary(name: &str, code: &str, control: &str, forbidden: &str) {
    let externs = externs();

    let output = rustc(externs, &format!("{name}-control"), control);
    assert!(
        output.status.success(),
        "{name}: the legal control no longer compiles:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = rustc(externs, name, forbidden);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "{name}: the API boundary is gone, this now compiles:\n{forbidden}"
    );
    let codes: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("error[")?.split(']').next())
        .collect();
    assert!(
        !codes.is_empty() && codes.iter().all(|found| *found == code),
        "{name}: expected only {code}, got:\n{stderr}"
    );
}

#[test]
fn read_only_connection_is_not_a_write_transaction_argument() {
    assert_boundary(
        "read_only_retry_write_txn",
        "E0308",
        r#"
use soldr_daemon::cache_lib::sqlite_open::{open_wal, retry_write_txn};
use std::{path::Path, time::Duration};
pub fn can_write(path: &Path) {
    let rw = open_wal(path, Duration::from_secs(1)).unwrap();
    let _ = retry_write_txn(&rw, Duration::from_secs(1), |_| Ok(()));
}
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::{open_read_only, retry_write_txn};
use std::{path::Path, time::Duration};
pub fn cannot_write(path: &Path) {
    let ro = open_read_only(path, Duration::from_secs(1)).unwrap();
    let _ = retry_write_txn(&ro, Duration::from_secs(1), |_| Ok(()));
}
"#,
    );
}

#[test]
fn read_only_connection_does_not_implement_deref() {
    assert_boundary(
        "read_only_deref",
        "E0277",
        r#"
use soldr_daemon::cache_lib::sqlite_open::WalReadWriteConn;
fn require_deref<T: std::ops::Deref>() {}
pub fn writable() { require_deref::<WalReadWriteConn>(); }
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::ReadOnlyConn;
fn require_deref<T: std::ops::Deref>() {}
pub fn read_only() { require_deref::<ReadOnlyConn>(); }
"#,
    );
}

#[test]
fn wal_bounded_connection_forbids_deref_and_raw_execute() {
    assert_boundary(
        "wal_bounded_no_deref",
        "E0277",
        r#"
use soldr_daemon::cache_lib::sqlite_open::WalReadWriteConn;
fn require_deref<T: std::ops::Deref>() {}
pub fn legacy_rw() { require_deref::<WalReadWriteConn>(); }
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::WalBoundedConn;
fn require_deref<T: std::ops::Deref>() {}
pub fn bounded() { require_deref::<WalBoundedConn>(); }
"#,
    );
    assert_boundary(
        "wal_bounded_no_raw_execute",
        "E0599",
        r#"
use soldr_daemon::cache_lib::sqlite_open::{open_wal_bounded, WalPolicy};
use std::{path::Path, time::Duration};
pub fn bounded_write_txn(path: &Path) {
    let conn = open_wal_bounded(path, Duration::from_secs(1), WalPolicy::durable_default(), |_| Ok(())).unwrap();
    let _ = conn.write_txn(Duration::from_secs(1), |_| Ok(()));
}
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::{open_wal_bounded, WalPolicy};
use std::{path::Path, time::Duration};
pub fn bypass_write_txn(path: &Path) {
    let conn = open_wal_bounded(path, Duration::from_secs(1), WalPolicy::durable_default(), |_| Ok(())).unwrap();
    let _ = conn.execute_batch("PRAGMA wal_autocheckpoint = 0;");
}
"#,
    );
}

#[test]
fn read_only_connection_has_no_write_txn_method() {
    assert_boundary(
        "read_only_write_txn_method",
        "E0599",
        r#"
use soldr_daemon::cache_lib::sqlite_open::open_wal;
use std::{path::Path, time::Duration};
pub fn has_write_txn(path: &Path) {
    let rw = open_wal(path, Duration::from_secs(1)).unwrap();
    let _ = rw.write_txn(Duration::from_secs(1), |_| Ok(()));
}
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::open_read_only;
use std::{path::Path, time::Duration};
pub fn no_write_txn_method(path: &Path) {
    let ro = open_read_only(path, Duration::from_secs(1)).unwrap();
    let _ = ro.write_txn(Duration::from_secs(1), |_| Ok(()));
}
"#,
    );
}

#[test]
fn quarantine_requires_the_recovery_lock() {
    assert_boundary(
        "quarantine_without_lock",
        "E0308",
        r#"
use soldr_daemon::cache_lib::sqlite_open::{quarantine_corrupt_files, RecoveryLockGuard};
pub fn locked(guard: &RecoveryLockGuard) {
    quarantine_corrupt_files(guard);
}
"#,
        r#"
use soldr_daemon::cache_lib::sqlite_open::quarantine_corrupt_files;
use std::path::Path;
pub fn unlocked() {
    quarantine_corrupt_files(Path::new("/tmp/foo.sqlite3"));
}
"#,
    );
}

#[test]
fn state_store_path_domains_do_not_mix() {
    assert_boundary(
        "db_path_domain_mismatch",
        "E0308",
        r#"
use soldr_daemon::cache_lib::state_store::{open_db, BuildsDomain, DbPath};
pub fn matched(builds: &DbPath<BuildsDomain>) -> std::io::Result<()> {
    let _builds = open_db::<BuildsDomain>(builds)?;
    Ok(())
}
"#,
        r#"
use soldr_daemon::cache_lib::state_store::{open_db, BuildsDomain, DbPath, TargetsDomain};
pub fn mismatched(targets: &DbPath<TargetsDomain>) -> std::io::Result<()> {
    let _builds = open_db::<BuildsDomain>(targets)?;
    Ok(())
}
"#,
    );
}

const RUSTUP_GUARD_CONTROL: &str = r#"
fn assert_type<T>() {}
pub fn exists() {
    assert_type::<soldr_daemon::core::rustup_home_lock::RustupHomeGuard>();
}
"#;

#[test]
fn rustup_home_guard_is_not_send() {
    assert_boundary(
        "rustup_home_guard_send",
        "E0277",
        RUSTUP_GUARD_CONTROL,
        r#"
fn assert_send<T: Send>() {}
pub fn forbidden() {
    assert_send::<soldr_daemon::core::rustup_home_lock::RustupHomeGuard>();
}
"#,
    );
}

#[test]
fn rustup_home_guard_is_not_sync() {
    assert_boundary(
        "rustup_home_guard_sync",
        "E0277",
        RUSTUP_GUARD_CONTROL,
        r#"
fn assert_sync<T: Sync>() {}
pub fn forbidden() {
    assert_sync::<soldr_daemon::core::rustup_home_lock::RustupHomeGuard>();
}
"#,
    );
}

#[test]
fn append_event_rejects_a_builds_handle() {
    assert_boundary(
        "append_event_builds_handle",
        "E0308",
        r#"
use soldr_daemon::cache_lib::state_store::{EventsDomain, StateDbHandle};
use soldr_daemon::daemon::db::{append_event_in, Event};
pub fn right_handle(events: &StateDbHandle<EventsDomain>, event: &Event) {
    let _ = append_event_in(events, event);
}
"#,
        r#"
use soldr_daemon::cache_lib::state_store::{BuildsDomain, StateDbHandle};
use soldr_daemon::daemon::db::{append_event_in, Event};
pub fn wrong_handle(builds: &StateDbHandle<BuildsDomain>, event: &Event) {
    let _ = append_event_in(builds, event);
}
"#,
    );
}

#[test]
fn offline_openers_require_an_owner_proof() {
    assert_boundary(
        "offline_forged_proof",
        "E0308",
        r#"
use soldr_daemon::cache_lib::state_store::{BuildsDomain, DbPath};
use soldr_daemon::daemon::offline_state_db::{get_build, StateDbOwnerProof};
pub fn real_proof(proof: StateDbOwnerProof<'_>, path: &DbPath<BuildsDomain>) {
    let _ = get_build(proof, path, 1);
}
"#,
        r#"
use soldr_daemon::cache_lib::state_store::{BuildsDomain, DbPath};
use soldr_daemon::daemon::offline_state_db::get_build;
pub fn forged_proof(path: &DbPath<BuildsDomain>) {
    let _ = get_build((), path, 1);
}
"#,
    );
}

#[test]
fn owner_proof_cannot_be_constructed_directly() {
    assert_boundary(
        "offline_construct_proof",
        "E0451",
        r#"
use soldr_daemon::daemon::lifecycle::RootOwnershipGuard;
use soldr_daemon::daemon::offline_state_db::StateDbOwnerProof;
pub fn minted(guard: &RootOwnershipGuard) -> StateDbOwnerProof<'_> {
    guard.state_db_proof()
}
"#,
        r#"
use soldr_daemon::daemon::offline_state_db::StateDbOwnerProof;
pub fn cannot_construct_proof_directly() -> StateDbOwnerProof<'static> {
    StateDbOwnerProof { _guard: todo!() }
}
"#,
    );
}

#[test]
fn offline_registry_cannot_outlive_the_root_guard() {
    assert_boundary(
        "offline_registry_outlives_guard",
        "E0505",
        r#"
use soldr_daemon::cache_lib::state_store::{DbPath, TargetsDomain};
use soldr_daemon::daemon::lifecycle::RootOwnershipGuard;
use soldr_daemon::daemon::offline_state_db::open_target_registry;
pub fn within_guard(guard: RootOwnershipGuard, path: &DbPath<TargetsDomain>) {
    let reg = open_target_registry(guard.state_db_proof(), path).unwrap();
    let _ = reg.list();
    drop(reg);
    drop(guard);
}
"#,
        r#"
use soldr_daemon::cache_lib::state_store::{DbPath, TargetsDomain};
use soldr_daemon::daemon::lifecycle::RootOwnershipGuard;
use soldr_daemon::daemon::offline_state_db::open_target_registry;
pub fn cannot_outlive_guard(guard: RootOwnershipGuard, path: &DbPath<TargetsDomain>) {
    let reg = open_target_registry(guard.state_db_proof(), path).unwrap();
    drop(guard);
    let _ = reg.list();
}
"#,
    );
}

#[test]
fn rss_ceiling_rejects_file_backed_totals() {
    assert_boundary(
        "rss_ceiling_total_rss",
        "E0308",
        r#"
use soldr_daemon::daemon::rss_ceiling::enforce_rss_ceiling;
use soldr_platform::host::resources::PrivateAnonBytes;
pub fn private_bytes() -> bool {
    enforce_rss_ceiling(PrivateAnonBytes::new(8), PrivateAnonBytes::new(4))
}
"#,
        r#"
use soldr_daemon::daemon::rss_ceiling::enforce_rss_ceiling;
use soldr_platform::host::resources::{PrivateAnonBytes, TotalRssBytes};
pub fn total_bytes() -> bool {
    enforce_rss_ceiling(TotalRssBytes::new(8), PrivateAnonBytes::new(4))
}
"#,
    );
}

#[test]
fn broker_route_claim_requires_bound_endpoints() {
    assert_boundary(
        "publish_without_bound_endpoints",
        "E0061",
        r#"
use soldr_daemon::core::SoldrPaths;
use soldr_daemon::daemon::backend_handle_adoption::publish_broker_route_claim;
use soldr_daemon::daemon::startup_typestate::BoundDaemonEndpoints;
pub fn bound(endpoints: &BoundDaemonEndpoints<'_>, paths: &SoldrPaths) {
    let _ = publish_broker_route_claim(endpoints, paths, todo!());
}
"#,
        r#"
use soldr_daemon::core::SoldrPaths;
use soldr_daemon::daemon::backend_handle_adoption::publish_broker_route_claim;
pub fn unbound(paths: &SoldrPaths) {
    let _ = publish_broker_route_claim(paths, todo!());
}
"#,
    );
}

const TERMINATE_CONTROL: &str = r#"
use soldr_daemon::daemon::lifecycle::terminate_verified_daemon;
use soldr_daemon::daemon::verified_process::{UnverifiedClaimOwner, VerifiedKillableDaemon};
pub fn verified(daemon: VerifiedKillableDaemon, _claim: UnverifiedClaimOwner) {
    terminate_verified_daemon(daemon, None);
}
"#;

#[test]
fn terminate_rejects_a_raw_pid() {
    assert_boundary(
        "terminate_raw_pid",
        "E0308",
        TERMINATE_CONTROL,
        r#"
use soldr_daemon::daemon::lifecycle::terminate_verified_daemon;
pub fn raw_pid() {
    terminate_verified_daemon(12345_u32, None);
}
"#,
    );
}

#[test]
fn terminate_rejects_an_unverified_claim() {
    assert_boundary(
        "terminate_unverified_claim",
        "E0308",
        TERMINATE_CONTROL,
        r#"
use soldr_daemon::daemon::lifecycle::terminate_verified_daemon;
use soldr_daemon::daemon::verified_process::UnverifiedClaimOwner;
pub fn unverified(claim: UnverifiedClaimOwner) {
    terminate_verified_daemon(claim, None);
}
"#,
    );
}
