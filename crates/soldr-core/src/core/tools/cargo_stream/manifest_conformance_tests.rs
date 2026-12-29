//! Bounded formal verification / exhaustive finite-domain conformance model
//! for the second non-Git tool family (`cargo_stream::manifest::Manifest`) and
//! its typed decoders (`soldr#5660`, `soldr#5548`, `forge-ci/ci.yml#737/#738`).
//!
//! Proves the formal conformance verification approach generalizes beyond Git
//! to a streaming, async Cargo manifest without any Git-specific assumptions.
//!
//! Exhaustively enumerates the finite product space:
//!
//! ```text
//! CargoProgram (4) × CargoColor (2) × CargoResolutionMode (2) × Deadline (2)
//!   × RootPathEdgeCase (6) × CargoStreamRequestCase (31)
//! ```
//!
//! and proves five invariants on EVERY rendered state:
//! 1. **Totality & determinism**: rendering never panics and repeated renders
//!    yield identical `(program, args, current_dir, deadline)`.
//! 2. **Executable identity**: `program == "cargo"` iff `CargoProgram::PathCargo`,
//!    or the exact OS-native explicit path (including spaces, leading dashes,
//!    Unicode, and non-UTF-8 bytes on Unix) iff `CargoProgram::Explicit(path)`.
//! 3. **Ordered subcommand & flag grammar**: `Version` emits strictly `["--version"]`;
//!    `Tree` emits `tree --color <c> [--locked --offline] [--manifest-path <p>] [--depth <d>]`;
//!    `Metadata` emits `metadata --format-version 1 --color <c> [--locked --offline] [--no-deps] [--manifest-path <p>]`.
//! 4. **Resolution & color provenance**: `--locked` and `--offline` are emitted as
//!    an indivisible adjacent pair iff `CargoResolutionMode::LockedOffline` on
//!    `Tree`/`Metadata`, never on `Version` or `Default`.
//! 5. **No false success credit**: missing program, nonzero exit, cancelled token,
//!    and malformed version/JSON payloads NEVER coerce to `Ok(...)`.
//!
//! Negative mutation-kill counterexample tests prove deliberately broken
//! renderers and unsound decoders are caught deterministically.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::manifest::{
    CargoColor, CargoProgram, CargoResolutionMode, CargoStreamOptions, Manifest, Request,
};
use super::{CargoMetadataSummary, CargoStreamClient, CargoStreamError, CargoVersion};
use crate::core::tools::async_transport::CancellationToken;
use crate::core::tools::ToolManifest;

#[derive(Debug, Clone, PartialEq, Eq)]
enum CargoConformanceViolation {
    WrongProgram {
        expected: OsString,
        actual: OsString,
    },
    WrongCurrentDir {
        expected: PathBuf,
        actual: Option<PathBuf>,
    },
    WrongDeadline {
        expected: Duration,
        actual: Duration,
    },
    VersionFlagLeak {
        args: Vec<OsString>,
    },
    MissingMetadataFormatVersion {
        args: Vec<OsString>,
    },
    ColorFlagMismatch {
        expected: &'static str,
        args: Vec<OsString>,
    },
    ResolutionFlagsMismatch {
        expected_locked_offline: bool,
        args: Vec<OsString>,
    },
    ManifestPathMismatch {
        expected: Option<PathBuf>,
        args: Vec<OsString>,
    },
    DepthMismatch {
        expected: Option<usize>,
        args: Vec<OsString>,
    },
    NoDepsMismatch {
        expected: bool,
        args: Vec<OsString>,
    },
    FalseSuccessOnFailure {
        case: &'static str,
    },
}

#[derive(Clone, Debug)]
enum CargoRequestCase {
    Version,
    Tree {
        manifest_path: Option<PathBuf>,
        depth: Option<usize>,
    },
    Metadata {
        manifest_path: Option<PathBuf>,
        no_deps: bool,
    },
}

impl CargoRequestCase {
    fn to_request(&self) -> Request<'_> {
        match self {
            Self::Version => Request::Version,
            Self::Tree {
                manifest_path,
                depth,
            } => Request::Tree {
                manifest_path: manifest_path.as_deref(),
                depth: *depth,
            },
            Self::Metadata {
                manifest_path,
                no_deps,
            } => Request::Metadata {
                manifest_path: manifest_path.as_deref(),
                no_deps: *no_deps,
            },
        }
    }
}

fn unix_non_utf8_path(raw: &[u8]) -> Option<PathBuf> {
    crate::platform::fs::os_string_from_raw_unix_bytes(raw).map(PathBuf::from)
}

fn program_edge_cases() -> Vec<CargoProgram> {
    let mut programs = vec![
        CargoProgram::PathCargo,
        CargoProgram::Explicit(PathBuf::from("/opt/rust/bin/cargo")),
        CargoProgram::Explicit(PathBuf::from("/tmp/dir with spaces/-cargo-wrapper")),
        CargoProgram::Explicit(PathBuf::from("/opt/ünîcödé/cargo's \"bin\"/cargo")),
    ];
    if let Some(non_utf8) = unix_non_utf8_path(b"/opt/non-utf8-\xff/cargo") {
        programs.push(CargoProgram::Explicit(non_utf8));
    }
    programs
}

fn root_path_edge_cases() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("."),
        PathBuf::from("/tmp/ws with spaces/member"),
        PathBuf::from("/tmp/-leading-dash-ws"),
        PathBuf::from("/tmp/wörkspace-日本語"),
        PathBuf::from("/tmp/ws's \"quoted\" $HOME"),
        PathBuf::from("nested/a/b/c"),
    ];
    if let Some(non_utf8) = unix_non_utf8_path(b"/tmp/non-utf8-\xfe-ws") {
        roots.push(non_utf8);
    }
    roots
}

fn manifest_path_edge_cases() -> Vec<Option<PathBuf>> {
    let mut paths = vec![
        None,
        Some(PathBuf::from("Cargo.toml")),
        Some(PathBuf::from("/tmp/ws with spaces/Cargo.toml")),
        Some(PathBuf::from("/tmp/-dash-dir/Cargo.toml")),
        Some(PathBuf::from("/tmp/ünîcödé/日本語/Cargo.toml")),
        Some(PathBuf::from("/tmp/quoted's \"dir\"/Cargo.toml")),
    ];
    if let Some(non_utf8) = unix_non_utf8_path(b"/tmp/non-utf8-\xfd/Cargo.toml") {
        paths.push(Some(non_utf8));
    }
    paths
}

fn all_request_cases() -> Vec<CargoRequestCase> {
    let mut out = vec![CargoRequestCase::Version];
    let manifest_paths = manifest_path_edge_cases();
    for mp in &manifest_paths {
        for depth in [None, Some(0), Some(1), Some(3)] {
            out.push(CargoRequestCase::Tree {
                manifest_path: mp.clone(),
                depth,
            });
        }
    }
    for mp in &manifest_paths {
        for no_deps in [false, true] {
            out.push(CargoRequestCase::Metadata {
                manifest_path: mp.clone(),
                no_deps,
            });
        }
    }
    out
}

fn all_option_tuples() -> Vec<CargoStreamOptions> {
    let programs = program_edge_cases();
    let colors = [CargoColor::Never, CargoColor::Always];
    let resolutions = [
        CargoResolutionMode::Default,
        CargoResolutionMode::LockedOffline,
    ];
    let deadlines = [crate::platform::wait::PROBE, Duration::from_secs(42)];
    let mut out = Vec::new();
    for program in &programs {
        for &color in &colors {
            for &resolution in &resolutions {
                for &deadline in &deadlines {
                    out.push(CargoStreamOptions {
                        program: program.clone(),
                        color,
                        resolution,
                        deadline,
                    });
                }
            }
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct RenderedCommand {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
}

impl RenderedCommand {
    fn from_command(cmd: &Command) -> Self {
        Self {
            program: cmd.get_program().to_os_string(),
            args: cmd.get_args().map(OsStr::to_os_string).collect(),
            cwd: cmd.get_current_dir().map(Path::to_path_buf),
        }
    }

    fn synthetic(program: &str, cwd: &Path, args: &[&str]) -> Self {
        Self {
            program: OsString::from(program),
            args: args.iter().map(OsString::from).collect(),
            cwd: Some(cwd.to_path_buf()),
        }
    }
}

fn expected_program_os(program: &CargoProgram) -> OsString {
    match program {
        CargoProgram::PathCargo => OsString::from("cargo"),
        CargoProgram::Explicit(path) => path.clone().into_os_string(),
    }
}

fn expected_color_str(color: CargoColor) -> &'static str {
    match color {
        CargoColor::Never => "never",
        CargoColor::Always => "always",
    }
}

fn check_resolution_flags(
    args: &[OsString],
    cursor: &mut usize,
    expected_locked: bool,
    violations: &mut Vec<CargoConformanceViolation>,
) {
    if expected_locked {
        if args.get(*cursor) == Some(&OsString::from("--locked"))
            && args.get(*cursor + 1) == Some(&OsString::from("--offline"))
        {
            *cursor += 2;
        } else {
            violations.push(CargoConformanceViolation::ResolutionFlagsMismatch {
                expected_locked_offline: true,
                args: args.to_vec(),
            });
        }
    } else if args
        .iter()
        .any(|a| a == OsStr::new("--locked") || a == OsStr::new("--offline"))
    {
        violations.push(CargoConformanceViolation::ResolutionFlagsMismatch {
            expected_locked_offline: false,
            args: args.to_vec(),
        });
    }
}

fn check_manifest_path(
    args: &[OsString],
    cursor: &mut usize,
    manifest_path: Option<&PathBuf>,
    violations: &mut Vec<CargoConformanceViolation>,
) {
    match manifest_path {
        Some(path) => {
            if args.get(*cursor) == Some(&OsString::from("--manifest-path"))
                && args.get(*cursor + 1) == Some(&path.clone().into_os_string())
            {
                *cursor += 2;
            } else {
                violations.push(CargoConformanceViolation::ManifestPathMismatch {
                    expected: Some(path.clone()),
                    args: args.to_vec(),
                });
            }
        }
        None => {
            if args.iter().any(|a| a == OsStr::new("--manifest-path")) {
                violations.push(CargoConformanceViolation::ManifestPathMismatch {
                    expected: None,
                    args: args.to_vec(),
                });
            }
        }
    }
}

fn verify_tree_args(
    args: &[OsString],
    expected_color: &'static str,
    expected_locked: bool,
    manifest_path: Option<&PathBuf>,
    depth: Option<usize>,
    violations: &mut Vec<CargoConformanceViolation>,
) {
    let mut cursor = 0usize;
    if args.get(cursor) != Some(&OsString::from("tree"))
        || args.get(cursor + 1) != Some(&OsString::from("--color"))
        || args.get(cursor + 2) != Some(&OsString::from(expected_color))
    {
        violations.push(CargoConformanceViolation::ColorFlagMismatch {
            expected: expected_color,
            args: args.to_vec(),
        });
    } else {
        cursor += 3;
    }

    check_resolution_flags(args, &mut cursor, expected_locked, violations);
    check_manifest_path(args, &mut cursor, manifest_path, violations);

    match depth {
        Some(level) => {
            if args.get(cursor) == Some(&OsString::from("--depth"))
                && args.get(cursor + 1) == Some(&OsString::from(level.to_string()))
            {
                cursor += 2;
            } else {
                violations.push(CargoConformanceViolation::DepthMismatch {
                    expected: Some(level),
                    args: args.to_vec(),
                });
            }
        }
        None => {
            if args.iter().any(|a| a == OsStr::new("--depth")) {
                violations.push(CargoConformanceViolation::DepthMismatch {
                    expected: None,
                    args: args.to_vec(),
                });
            }
        }
    }

    if violations.is_empty() && cursor != args.len() {
        violations.push(CargoConformanceViolation::DepthMismatch {
            expected: depth,
            args: args.to_vec(),
        });
    }
}

fn verify_metadata_args(
    args: &[OsString],
    expected_color: &'static str,
    expected_locked: bool,
    manifest_path: Option<&PathBuf>,
    no_deps: bool,
    violations: &mut Vec<CargoConformanceViolation>,
) {
    let mut cursor = 0usize;
    if args.get(cursor) != Some(&OsString::from("metadata"))
        || args.get(cursor + 1) != Some(&OsString::from("--format-version"))
        || args.get(cursor + 2) != Some(&OsString::from("1"))
    {
        violations.push(CargoConformanceViolation::MissingMetadataFormatVersion {
            args: args.to_vec(),
        });
    } else {
        cursor += 3;
    }

    if args.get(cursor) != Some(&OsString::from("--color"))
        || args.get(cursor + 1) != Some(&OsString::from(expected_color))
    {
        violations.push(CargoConformanceViolation::ColorFlagMismatch {
            expected: expected_color,
            args: args.to_vec(),
        });
    } else {
        cursor += 2;
    }

    check_resolution_flags(args, &mut cursor, expected_locked, violations);

    if no_deps {
        if args.get(cursor) == Some(&OsString::from("--no-deps")) {
            cursor += 1;
        } else {
            violations.push(CargoConformanceViolation::NoDepsMismatch {
                expected: true,
                args: args.to_vec(),
            });
        }
    } else if args.iter().any(|a| a == OsStr::new("--no-deps")) {
        violations.push(CargoConformanceViolation::NoDepsMismatch {
            expected: false,
            args: args.to_vec(),
        });
    }

    check_manifest_path(args, &mut cursor, manifest_path, violations);

    if violations.is_empty() && cursor != args.len() {
        violations.push(CargoConformanceViolation::ManifestPathMismatch {
            expected: manifest_path.cloned(),
            args: args.to_vec(),
        });
    }
}

fn verify_cargo_rendered_command(
    options: &CargoStreamOptions,
    root: &Path,
    case: &CargoRequestCase,
    actual_deadline: Duration,
    cmd: &RenderedCommand,
) -> Result<(), Vec<CargoConformanceViolation>> {
    let mut violations = Vec::new();
    let args = &cmd.args;

    let expected_prog = expected_program_os(&options.program);
    if cmd.program.as_os_str() != expected_prog.as_os_str() {
        violations.push(CargoConformanceViolation::WrongProgram {
            expected: expected_prog,
            actual: cmd.program.clone(),
        });
    }
    if cmd.cwd.as_deref() != Some(root) {
        violations.push(CargoConformanceViolation::WrongCurrentDir {
            expected: root.to_path_buf(),
            actual: cmd.cwd.clone(),
        });
    }
    if actual_deadline != options.deadline {
        violations.push(CargoConformanceViolation::WrongDeadline {
            expected: options.deadline,
            actual: actual_deadline,
        });
    }

    let expected_color = expected_color_str(options.color);
    let expected_locked = matches!(options.resolution, CargoResolutionMode::LockedOffline);

    match case {
        CargoRequestCase::Version => {
            if args.as_slice() != [OsString::from("--version")] {
                violations.push(CargoConformanceViolation::VersionFlagLeak { args: args.clone() });
            }
        }
        CargoRequestCase::Tree {
            manifest_path,
            depth,
        } => verify_tree_args(
            args,
            expected_color,
            expected_locked,
            manifest_path.as_ref(),
            *depth,
            &mut violations,
        ),
        CargoRequestCase::Metadata {
            manifest_path,
            no_deps,
        } => verify_metadata_args(
            args,
            expected_color,
            expected_locked,
            manifest_path.as_ref(),
            *no_deps,
            &mut violations,
        ),
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn verify_cargo_outcome_soundness<T, E>(
    case: &'static str,
    result: Result<T, E>,
) -> Result<(), CargoConformanceViolation> {
    if result.is_ok() {
        Err(CargoConformanceViolation::FalseSuccessOnFailure { case })
    } else {
        Ok(())
    }
}

fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread tokio runtime");
    rt.block_on(future)
}

#[test]
fn cargo_stream_manifest_exhaustive_finite_domain_conformance() {
    let options_list = all_option_tuples();
    let roots = root_path_edge_cases();
    let requests = all_request_cases();
    let mut states_verified = 0usize;

    for options in &options_list {
        for root in &roots {
            let manifest = Manifest::new(root, options.clone());
            for case in &requests {
                let cmd_a = manifest.render(case.to_request());
                let cmd_b = manifest.render(case.to_request());

                // Invariant 1: Determinism.
                let sig_a = RenderedCommand::from_command(&cmd_a);
                let sig_b = RenderedCommand::from_command(&cmd_b);
                assert_eq!(
                    sig_a, sig_b,
                    "non-deterministic render for options={options:?}, root={root:?}, case={case:?}"
                );

                // Invariants 2, 3, 4: program identity, cwd, deadline, flag grammar, provenance.
                if let Err(violations) =
                    verify_cargo_rendered_command(options, root, case, manifest.deadline(), &sig_a)
                {
                    panic!(
                        "CargoStream manifest conformance violation for options={options:?}, \
                         root={root:?}, case={case:?}: {violations:?}"
                    );
                }
                states_verified += 1;
            }
        }
    }

    let expected_states = options_list.len() * roots.len() * requests.len();
    assert_eq!(states_verified, expected_states);
    assert!(
        states_verified >= 3_000,
        "expected >= 3,000 exhaustively checked CargoStream states, got {states_verified}"
    );
}

#[test]
fn cargo_stream_no_false_success_credit_on_malformed_output_missing_program_or_nonzero_exit() {
    // Malformed version banners must NEVER succeed.
    for bad_ver in ["", "   ", "cargo", "rustc 1.100.1", "cargo not-a-version"] {
        verify_cargo_outcome_soundness("CargoVersion::parse", CargoVersion::parse(bad_ver))
            .expect("malformed cargo --version must not succeed");
    }

    // Malformed metadata JSON payloads must NEVER succeed.
    for bad_json in [
        b"" as &[u8],
        b"not-json",
        b"{}",
        br#"{"workspace_root":"","packages":[],"workspace_members":[]}"#,
        br#"{"workspace_root":"/tmp","workspace_members":[]}"#,
        br#"{"workspace_root":"/tmp","packages":[]}"#,
        br#"{"workspace_root":"/tmp","packages":[],"workspace_members":[123]}"#,
    ] {
        verify_cargo_outcome_soundness(
            "CargoMetadataSummary::parse_json",
            CargoMetadataSummary::parse_json(bad_json),
        )
        .expect("malformed metadata JSON must not succeed");
    }

    // Missing program, pre-cancelled token, and nonexistent manifest exit must NEVER succeed.
    block_on_single_thread(async {
        let missing_bin = CargoStreamClient::with_options(
            Path::new("."),
            CargoStreamOptions {
                program: CargoProgram::Explicit(PathBuf::from(
                    "soldr-nonexistent-cargo-conformance-5660",
                )),
                ..CargoStreamOptions::default()
            },
        );
        let res = missing_bin.version().await;
        assert!(matches!(res, Err(CargoStreamError::MissingProgram(_))));
        verify_cargo_outcome_soundness("missing cargo binary", res)
            .expect("missing program must not succeed");

        let token = CancellationToken::new();
        token.cancel();
        let cancelled = CargoStreamClient::new(Path::new("."))
            .with_cancellation(token)
            .stream_tree(None, Some(0))
            .await;
        assert!(matches!(cancelled, Err(CargoStreamError::Cancelled(_))));
        verify_cargo_outcome_soundness("cancelled stream_tree", cancelled)
            .expect("cancelled stream must not succeed");

        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let missing_toml = tmp.path().join("MissingCargo.toml");
        let exit_res = CargoStreamClient::with_options(
            tmp.path(),
            CargoStreamOptions {
                program: super::test_cargo_program(),
                ..CargoStreamOptions::default()
            },
        )
        .metadata_summary(Some(&missing_toml), true)
        .await;
        assert!(matches!(exit_res, Err(CargoStreamError::Exit { .. })));
        verify_cargo_outcome_soundness("nonzero exit missing Cargo.toml", exit_res)
            .expect("nonzero exit must not succeed");
    });
}

// ============================================================================
// Deliberately broken renderer & decoder counterexample tests (negative tests)
// ============================================================================

#[test]
fn counterexample_catches_missing_format_version_in_metadata() {
    let root = Path::new("/tmp/ws");
    let options = CargoStreamOptions::default();
    let case = CargoRequestCase::Metadata {
        manifest_path: None,
        no_deps: true,
    };

    // Deliberately broken renderer omitting `--format-version 1`.
    let broken = RenderedCommand::synthetic(
        "cargo",
        root,
        &["metadata", "--color", "never", "--no-deps"],
    );

    let violations =
        verify_cargo_rendered_command(&options, root, &case, options.deadline, &broken)
            .expect_err("broken metadata renderer omitting --format-version 1 MUST fail");
    assert!(
        violations.iter().any(|v| matches!(
            v,
            CargoConformanceViolation::MissingMetadataFormatVersion { .. }
        )),
        "expected MissingMetadataFormatVersion counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_partial_locked_without_offline() {
    let root = Path::new("/tmp/ws");
    let options = CargoStreamOptions {
        resolution: CargoResolutionMode::LockedOffline,
        ..CargoStreamOptions::default()
    };
    let case = CargoRequestCase::Tree {
        manifest_path: None,
        depth: Some(1),
    };

    // Deliberately broken renderer emitting `--locked` without `--offline`.
    let broken = RenderedCommand::synthetic(
        "cargo",
        root,
        &["tree", "--color", "never", "--locked", "--depth", "1"],
    );

    let violations =
        verify_cargo_rendered_command(&options, root, &case, options.deadline, &broken)
            .expect_err("broken renderer emitting --locked without --offline MUST fail");
    assert!(
        violations.iter().any(|v| matches!(
            v,
            CargoConformanceViolation::ResolutionFlagsMismatch {
                expected_locked_offline: true,
                ..
            }
        )),
        "expected ResolutionFlagsMismatch counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_flag_leak_into_version_probe() {
    let root = Path::new("/tmp/ws");
    let options = CargoStreamOptions {
        resolution: CargoResolutionMode::LockedOffline,
        ..CargoStreamOptions::default()
    };
    let case = CargoRequestCase::Version;

    // Deliberately broken renderer leaking `--color never` into `--version`.
    let broken = RenderedCommand::synthetic("cargo", root, &["--version", "--color", "never"]);

    let violations =
        verify_cargo_rendered_command(&options, root, &case, options.deadline, &broken)
            .expect_err("broken version renderer leaking extra flags MUST fail");
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, CargoConformanceViolation::VersionFlagLeak { .. })),
        "expected VersionFlagLeak counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_manifest_path_split_on_spaces() {
    let root = Path::new("/tmp/ws");
    let spaced = PathBuf::from("/tmp/ws with spaces/Cargo.toml");
    let options = CargoStreamOptions::default();
    let case = CargoRequestCase::Tree {
        manifest_path: Some(spaced),
        depth: None,
    };

    // Deliberately broken renderer that splits spaced path into separate argv tokens.
    let broken = RenderedCommand::synthetic(
        "cargo",
        root,
        &[
            "tree",
            "--color",
            "never",
            "--manifest-path",
            "/tmp/ws",
            "with",
            "spaces/Cargo.toml",
        ],
    );

    let violations =
        verify_cargo_rendered_command(&options, root, &case, options.deadline, &broken)
            .expect_err("broken renderer splitting spaced --manifest-path MUST fail");
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, CargoConformanceViolation::ManifestPathMismatch { .. })),
        "expected ManifestPathMismatch counterexample, got: {violations:?}"
    );
}

#[test]
fn counterexample_catches_silent_malformed_json_coercion() {
    let broken_decoder = |_bytes: &[u8]| -> Result<CargoMetadataSummary, CargoStreamError> {
        Ok(CargoMetadataSummary {
            workspace_root: PathBuf::from("/fallback"),
            package_count: 0,
            workspace_members: Vec::new(),
        })
    };

    let violation = verify_cargo_outcome_soundness(
        "broken malformed JSON -> empty summary",
        broken_decoder(b"{corrupt"),
    )
    .expect_err("broken decoder coercing malformed JSON to Ok MUST be caught");
    assert_eq!(
        violation,
        CargoConformanceViolation::FalseSuccessOnFailure {
            case: "broken malformed JSON -> empty summary",
        }
    );
}

#[test]
fn counterexample_catches_lossy_utf8_program_and_manifest_path() {
    let (Some(non_utf8_program), Some(non_utf8_root), Some(non_utf8_manifest)) = (
        unix_non_utf8_path(b"/opt/non-utf8-\xff/cargo"),
        unix_non_utf8_path(b"/tmp/non-utf8-\xfe-ws"),
        unix_non_utf8_path(b"/tmp/non-utf8-\xfd/Cargo.toml"),
    ) else {
        return;
    };
    let options = CargoStreamOptions {
        program: CargoProgram::Explicit(non_utf8_program.clone()),
        ..CargoStreamOptions::default()
    };
    let case = CargoRequestCase::Tree {
        manifest_path: Some(non_utf8_manifest.clone()),
        depth: None,
    };

    // Deliberately broken renderer coercing non-UTF-8 Unix paths via to_string_lossy().
    let broken = RenderedCommand {
        program: OsString::from(non_utf8_program.to_string_lossy().into_owned()),
        args: vec![
            OsString::from("tree"),
            OsString::from("--color"),
            OsString::from("never"),
            OsString::from("--manifest-path"),
            OsString::from(non_utf8_manifest.to_string_lossy().into_owned()),
        ],
        cwd: Some(non_utf8_root.clone()),
    };

    let violations =
        verify_cargo_rendered_command(&options, &non_utf8_root, &case, options.deadline, &broken)
            .expect_err("broken lossy UTF-8 cargo_stream renderer MUST fail verification");
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, CargoConformanceViolation::WrongProgram { .. })),
        "expected WrongProgram counterexample, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, CargoConformanceViolation::ManifestPathMismatch { .. })),
        "expected ManifestPathMismatch counterexample, got: {violations:?}"
    );
}
