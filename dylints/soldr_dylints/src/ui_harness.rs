//! Lightweight `compiletest_rs` UI test harness for `soldr_dylints` (`soldr#5466`).
//!
//! Replaces `dylint_testing` (which dragged in `dylint` -> `dylint_internal` ->
//! `git2` -> `libgit2-sys`, causing 206 duplicate C/Rust compilations and a
//! nested `cargo build` inside tests). Consumes the prebuilt cdylib passed via
//! `SOLDR_DYLINT_PREBUILT_LIB` when orchestrated by `soldr ci-test`, or builds
//! the zero-dependency cdylib once via `cargo build --lib` for standalone runs.

use crate::ui_harness_env::EnvKey;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

const DRIVER_FILENAMES: &[&str] = &["dylint-driver", "dylint-driver.exe", "dylint-driver.cmd"];
const PINNED_DRIVER_VERSION_DIR: &str = "v6.6.0";
const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Eagerly parsed environment inputs for the UI test harness.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UiHarnessConfig {
    prebuilt_lib: Option<PathBuf>,
    dylint_driver_path: Option<PathBuf>,
    dylint_home: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    cargo_bin: PathBuf,
    cargo_target_dir: Option<PathBuf>,
    toolchain: String,
    manifest_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LibrarySource {
    /// Consume a prebuilt library directly (zero nested `cargo build`).
    Prebuilt(PathBuf),
    /// Standalone `cargo test --lib` without `SOLDR_DYLINT_PREBUILT_LIB`:
    /// build the zero-dependency cdylib once into `target_dir`.
    BuildWithCargo {
        cargo_bin: PathBuf,
        manifest_dir: PathBuf,
        target_dir: Option<PathBuf>,
        toolchain: String,
    },
}

struct UiRuntime {
    driver: PathBuf,
}

static UI_RUNTIME: OnceLock<UiRuntime> = OnceLock::new();
static UI_LOCK: Mutex<()> = Mutex::new(());

impl UiHarnessConfig {
    fn from_env() -> Self {
        let prebuilt_lib = non_empty_path(EnvKey::SoldrDylintPrebuiltLib);
        let dylint_driver_path = non_empty_path(EnvKey::DylintDriverPath);
        let dylint_home = non_empty_path(EnvKey::DylintHome);
        let home_dir = non_empty_path(EnvKey::Home).or_else(|| non_empty_path(EnvKey::Userprofile));
        let cargo_bin = non_empty_path(EnvKey::Cargo).unwrap_or_else(|| PathBuf::from("cargo"));
        let cargo_target_dir = non_empty_path(EnvKey::CargoTargetDir).or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| infer_target_dir_from_exe(&exe))
        });
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let toolchain = non_empty_string(EnvKey::RustupToolchain)
            .or_else(|| option_env!("RUSTUP_TOOLCHAIN").map(str::to_owned))
            .or_else(|| read_toolchain_channel(&manifest_dir.join("rust-toolchain.toml")))
            .expect("unable to determine active nightly toolchain for soldr_dylints UI tests");
        Self {
            prebuilt_lib,
            dylint_driver_path,
            dylint_home,
            home_dir,
            cargo_bin,
            cargo_target_dir,
            toolchain,
            manifest_dir,
        }
    }
}

fn non_empty_path(key: EnvKey) -> Option<PathBuf> {
    key.get_os()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn non_empty_string(key: EnvKey) -> Option<String> {
    key.var()
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn read_toolchain_channel(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("channel") {
            let value = rest.trim().strip_prefix('=')?.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Infer Cargo's `--target-dir` from the running test executable path
/// (`<target_dir>/debug/deps/<bin>` or `<target_dir>/debug/build/<pkg>/<hash>/out/<bin>`).
fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for ancestor in exe.ancestors() {
        let name = ancestor.file_name().and_then(|s| s.to_str());
        if matches!(name, Some("debug" | "release")) {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

/// Strip a host-triple suffix from a dated nightly channel if present
/// (e.g. `nightly-2026-11-13-x86_64-unknown-linux-gnu` -> `nightly-2026-11-13`).
fn bare_nightly_channel(toolchain: &str) -> Option<&str> {
    let rest = toolchain.strip_prefix("nightly-")?;
    if rest.len() > 10 && rest.as_bytes().get(10) == Some(&b'-') {
        Some(&toolchain[.."nightly-".len() + 10])
    } else {
        None
    }
}

fn driver_search_candidates(config: &UiHarnessConfig) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = &config.dylint_driver_path {
        roots.push(dir.clone());
    }
    if let Some(home) = &config.dylint_home {
        roots.push(home.join("drivers"));
        roots.push(home.join("drivers").join(PINNED_DRIVER_VERSION_DIR));
    }
    if let Some(home) = &config.home_dir {
        let soldr_drivers = home.join(".soldr").join("dylint").join("drivers");
        roots.push(soldr_drivers.join(PINNED_DRIVER_VERSION_DIR));
        roots.push(soldr_drivers);
        roots.push(home.join(".dylint_drivers"));
    }

    let mut channels = vec![config.toolchain.as_str()];
    if let Some(bare) = bare_nightly_channel(&config.toolchain) {
        if bare != config.toolchain {
            channels.push(bare);
        }
    }

    let mut candidates = Vec::new();
    for root in roots {
        for channel in &channels {
            let dir = root.join(channel);
            for file in DRIVER_FILENAMES {
                candidates.push(dir.join(file));
            }
        }
    }
    candidates
}

fn resolve_library_source(config: &UiHarnessConfig) -> LibrarySource {
    if let Some(prebuilt) = &config.prebuilt_lib {
        return LibrarySource::Prebuilt(prebuilt.clone());
    }
    LibrarySource::BuildWithCargo {
        cargo_bin: config.cargo_bin.clone(),
        manifest_dir: config.manifest_dir.clone(),
        target_dir: config.cargo_target_dir.clone(),
        toolchain: config.toolchain.clone(),
    }
}

fn suffixed_library_filename(crate_name: &str, toolchain: &str) -> String {
    format!(
        "{}{crate_name}@{toolchain}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

fn plain_library_filename(crate_name: &str) -> String {
    format!(
        "{}{crate_name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

fn format_target_rustcflags(flags: &[String]) -> String {
    if flags.is_empty() {
        "--emit=metadata -Zui-testing".to_owned()
    } else {
        format!("{} --emit=metadata -Zui-testing", flags.join(" "))
    }
}

fn stage_built_library(debug_dir: &Path, crate_name: &str, toolchain: &str) -> PathBuf {
    let suffixed = debug_dir.join(suffixed_library_filename(crate_name, toolchain));
    let plain = debug_dir.join(plain_library_filename(crate_name));
    if plain.is_file() {
        let tmp = debug_dir.join(format!(
            ".{}.{}.tmp",
            suffixed_library_filename(crate_name, toolchain),
            std::process::id()
        ));
        std::fs::copy(&plain, &tmp).expect("copy built lint library to temp path");
        std::fs::rename(&tmp, &suffixed).expect("rename lint library to suffixed path");
        return suffixed;
    }
    assert!(
        suffixed.is_file(),
        "expected built lint library at {} or {}",
        suffixed.display(),
        plain.display()
    );
    suffixed
}

fn materialize_library(source: LibrarySource) -> PathBuf {
    match source {
        LibrarySource::Prebuilt(path) => {
            assert!(
                path.is_file(),
                "SOLDR_DYLINT_PREBUILT_LIB does not point to an existing file: {}",
                path.display()
            );
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            assert!(
                file_name.contains('@'),
                "SOLDR_DYLINT_PREBUILT_LIB must use dylint-driver's `<prefix><crate>@<toolchain><suffix>` filename, got: {}",
                path.display()
            );
            path
        }
        LibrarySource::BuildWithCargo {
            cargo_bin,
            manifest_dir,
            target_dir,
            toolchain,
        } => {
            let mut cmd = Command::new(&cargo_bin);
            cmd.current_dir(&manifest_dir).args(["build", "--lib"]);
            if let Some(dir) = &target_dir {
                cmd.arg("--target-dir").arg(dir);
            }
            let status = cmd.status().unwrap_or_else(|err| {
                panic!("failed to run `{}` build --lib: {err}", cargo_bin.display())
            });
            assert!(
                status.success(),
                "`{} build --lib` failed with {status}",
                cargo_bin.display()
            );
            let effective_target = target_dir.unwrap_or_else(|| manifest_dir.join("target"));
            let debug_dir = effective_target.join("debug");
            stage_built_library(&debug_dir, CRATE_NAME, &toolchain)
        }
    }
}

fn initialize_runtime() -> &'static UiRuntime {
    UI_RUNTIME.get_or_init(|| {
        let config = UiHarnessConfig::from_env();
        let candidates = driver_search_candidates(&config);
        let driver = candidates
            .iter()
            .find(|path| path.is_file())
            .cloned()
            .unwrap_or_else(|| {
                let checked = candidates
                    .iter()
                    .map(|p| format!("  - {}", p.display()))
                    .collect::<Vec<_>>()
                    .join("\n");
                panic!(
                    "could not locate dylint-driver for toolchain `{}` (set DYLINT_DRIVER_PATH or DYLINT_HOME). Checked:\n{checked}",
                    config.toolchain
                );
            });
        let library = materialize_library(resolve_library_source(&config));
        let dylint_libs =
            serde_json::to_string(&[&library]).expect("serialize DYLINT_LIBS JSON array");
        EnvKey::ClippyDisableDocsLinks.set_process_var("true");
        EnvKey::DylintLibs.set_process_var(&dylint_libs);
        UiRuntime { driver }
    })
}

fn build_test_opts(config: &compiletest_rs::Config) -> tester::TestOpts {
    // soldr#5466 / soldr#5505: `compiletest_rs::test_opts` hardcodes
    // `ColorConfig::AutoColor`, which triggers `term::Error::ColorOutOfRange`
    // under `TERM=dumb` on a PTY. Force `NeverColor` so `tester` never invokes
    // terminal color escapes.
    let mut opts = compiletest_rs::test_opts(config);
    opts.color = tester::ColorConfig::NeverColor;
    opts
}

fn assert_console_result(lint: &str, result: std::io::Result<bool>) {
    match result {
        Ok(true) => {}
        Ok(false) => panic!("Dylint UI tests failed for ui/{lint}"),
        Err(err) => panic!("compiletest I/O failure for ui/{lint}: {err}"),
    }
}

fn run_console_suite(lint: &str, opts: &tester::TestOpts, tests: Vec<tester::TestDescAndFn>) {
    assert!(
        !tests.is_empty(),
        "ui/{lint} discovered zero compiletest UI fixtures"
    );
    assert_console_result(lint, tester::run_tests_console(opts, tests));
}

pub(crate) fn run_ui_suite(lint: &str, flags: Vec<String>) {
    let _guard = UI_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = initialize_runtime();
    let config = compiletest_rs::Config {
        mode: compiletest_rs::common::Mode::Ui,
        rustc_path: runtime.driver.clone(),
        src_base: PathBuf::from(format!("ui/{lint}")),
        target_rustcflags: Some(format_target_rustcflags(&flags)),
        color: tester::ColorConfig::NeverColor,
        ..compiletest_rs::Config::default()
    };
    // soldr#5466 / soldr#5505: `compiletest_rs::run_tests` swallows `Err(e)`
    // (such as `ColorOutOfRange` under `TERM=dumb`), silently aborting after
    // the first fixture with exit 0. Call `make_tests` + `run_console_suite`
    // directly with `NeverColor` and fail loudly on any failure or I/O error.
    let opts = build_test_opts(&config);
    let tests = compiletest_rs::make_tests(&config);
    run_console_suite(lint, &opts, tests);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> UiHarnessConfig {
        UiHarnessConfig {
            prebuilt_lib: None,
            dylint_driver_path: None,
            dylint_home: Some(PathBuf::from("/dylint-home")),
            home_dir: Some(PathBuf::from("/home/tester")),
            cargo_bin: PathBuf::from("/usr/bin/cargo"),
            cargo_target_dir: Some(PathBuf::from("/work/target/dylint/tests")),
            toolchain: "nightly-2026-11-13-x86_64-unknown-linux-gnu".to_owned(),
            manifest_dir: PathBuf::from("/work/dylints/soldr_dylints"),
        }
    }

    #[test]
    fn bare_nightly_strips_host_triple_only() {
        assert_eq!(
            bare_nightly_channel("nightly-2026-11-13-x86_64-unknown-linux-gnu"),
            Some("nightly-2026-11-13")
        );
        assert_eq!(bare_nightly_channel("nightly-2026-11-13"), None);
        assert_eq!(bare_nightly_channel("stable"), None);
    }

    #[test]
    fn prebuilt_lib_takes_precedence_over_cargo_build() {
        let mut config = sample_config();
        assert!(matches!(
            resolve_library_source(&config),
            LibrarySource::BuildWithCargo { .. }
        ));
        let prebuilt =
            PathBuf::from("/work/target/dylint/libraries/release/libsoldr_dylints@nightly.so");
        config.prebuilt_lib = Some(prebuilt.clone());
        assert_eq!(
            resolve_library_source(&config),
            LibrarySource::Prebuilt(prebuilt)
        );
    }

    #[test]
    fn driver_search_respects_driver_path_then_dylint_home_then_home() {
        let mut config = sample_config();
        config.dylint_driver_path = Some(PathBuf::from("/override-drivers"));
        let candidates = driver_search_candidates(&config);
        assert_eq!(
            candidates[0],
            PathBuf::from(
                "/override-drivers/nightly-2026-11-13-x86_64-unknown-linux-gnu/dylint-driver"
            )
        );
        assert!(candidates.contains(&PathBuf::from(
            "/dylint-home/drivers/nightly-2026-11-13-x86_64-unknown-linux-gnu/dylint-driver"
        )));
        assert!(candidates.contains(&PathBuf::from(
            "/dylint-home/drivers/nightly-2026-11-13/dylint-driver"
        )));
        assert!(candidates.contains(&PathBuf::from(
            "/home/tester/.soldr/dylint/drivers/v6.6.0/nightly-2026-11-13-x86_64-unknown-linux-gnu/dylint-driver"
        )));
    }

    #[test]
    fn infer_target_dir_handles_deps_and_build_dir_layouts() {
        assert_eq!(
            infer_target_dir_from_exe(Path::new(
                "/repo/target/dylint/tests/debug/deps/soldr_dylints-1234"
            )),
            Some(PathBuf::from("/repo/target/dylint/tests"))
        );
        assert_eq!(
            infer_target_dir_from_exe(Path::new(
                "/repo/target/dylint/tests/debug/build/soldr_dylints/abcd/out/soldr_dylints-1234"
            )),
            Some(PathBuf::from("/repo/target/dylint/tests"))
        );
    }

    #[test]
    fn format_target_rustcflags_appends_ui_testing_flags() {
        assert_eq!(
            format_target_rustcflags(&[]),
            "--emit=metadata -Zui-testing"
        );
        assert_eq!(
            format_target_rustcflags(&["-Afoo".to_owned(), "-Abar".to_owned()]),
            "-Afoo -Abar --emit=metadata -Zui-testing"
        );
    }

    #[test]
    fn build_test_opts_forces_never_color_over_compiletest_auto_color() {
        let config = compiletest_rs::Config {
            color: tester::ColorConfig::NeverColor,
            ..compiletest_rs::Config::default()
        };
        let upstream = compiletest_rs::test_opts(&config);
        assert!(
            matches!(upstream.color, tester::ColorConfig::AutoColor),
            "expected upstream compiletest_rs::test_opts to return AutoColor"
        );

        let opts = build_test_opts(&config);
        assert!(
            matches!(opts.color, tester::ColorConfig::NeverColor),
            "build_test_opts must force ColorConfig::NeverColor"
        );
        assert!(!opts.use_color(), "NeverColor must disable terminal color");
    }

    #[test]
    fn assert_console_result_panics_on_failure_and_io_error() {
        assert_console_result("ok_suite", Ok(true));

        let failed = std::panic::catch_unwind(|| {
            assert_console_result("failing_suite", Ok(false));
        })
        .expect_err("Ok(false) must panic loudly");
        let failed_msg = panic_message(&*failed);
        assert!(
            failed_msg.contains("Dylint UI tests failed for ui/failing_suite"),
            "unexpected failure panic: {failed_msg}"
        );

        let io_err = std::panic::catch_unwind(|| {
            assert_console_result(
                "io_error_suite",
                Err(std::io::Error::other("ColorOutOfRange")),
            );
        })
        .expect_err("Err(_) must panic loudly instead of silently passing");
        let io_msg = panic_message(&*io_err);
        assert!(
            io_msg.contains("compiletest I/O failure for ui/io_error_suite")
                && io_msg.contains("ColorOutOfRange"),
            "unexpected I/O error panic: {io_msg}"
        );
    }

    #[test]
    fn run_console_suite_executes_all_fixtures_and_fails_loudly_on_mismatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn synthetic_fixture(
            name: &'static str,
            body: impl FnOnce() + Send + 'static,
        ) -> tester::TestDescAndFn {
            tester::TestDescAndFn {
                desc: tester::TestDesc {
                    name: tester::TestName::StaticTestName(name),
                    ignore: false,
                    should_panic: tester::ShouldPanic::No,
                    allow_fail: false,
                    test_type: tester::TestType::IntegrationTest,
                },
                testfn: tester::TestFn::DynTestFn(Box::new(body)),
            }
        }

        let config = compiletest_rs::Config {
            color: tester::ColorConfig::NeverColor,
            ..compiletest_rs::Config::default()
        };
        let mut opts = build_test_opts(&config);
        opts.test_threads = Some(1);

        let pass_count = Arc::new(AtomicUsize::new(0));
        let p1 = Arc::clone(&pass_count);
        let p2 = Arc::clone(&pass_count);
        run_console_suite(
            "passing_multi_fixture",
            &opts,
            vec![
                synthetic_fixture("fixture_1_ok", move || {
                    p1.fetch_add(1, Ordering::SeqCst);
                }),
                synthetic_fixture("fixture_2_ok", move || {
                    p2.fetch_add(1, Ordering::SeqCst);
                }),
            ],
        );
        assert_eq!(
            pass_count.load(Ordering::SeqCst),
            2,
            "all passing fixtures must execute"
        );

        let fail_count = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fail_count);
        let f2 = Arc::clone(&fail_count);
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_console_suite(
                "failing_multi_fixture",
                &opts,
                vec![
                    synthetic_fixture("fixture_1_mismatch", move || {
                        f1.fetch_add(1, Ordering::SeqCst);
                        panic!("simulated stderr mismatch in fixture 1");
                    }),
                    synthetic_fixture("fixture_2_must_still_run", move || {
                        f2.fetch_add(1, Ordering::SeqCst);
                    }),
                ],
            );
        }))
        .expect_err("a failing fixture must panic loudly, never return ok");
        let msg = panic_message(&*err);
        assert!(
            msg.contains("Dylint UI tests failed for ui/failing_multi_fixture"),
            "unexpected panic message: {msg}"
        );
        assert_eq!(
            fail_count.load(Ordering::SeqCst),
            2,
            "fixture #2 must still execute after fixture #1 fails (no ColorOutOfRange abort)"
        );
    }

    #[test]
    fn stage_built_library_refreshes_stale_suffixed_copy_from_plain() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "soldr-dylints-stage-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create temp debug dir");
        let _guard = TempDirGuard(root.clone());

        let toolchain = "nightly-2026-11-13-x86_64-unknown-linux-gnu";
        let suffixed_path = root.join(suffixed_library_filename(CRATE_NAME, toolchain));
        let plain_path = root.join(plain_library_filename(CRATE_NAME));

        // Pre-seed a stale suffixed library alongside a freshly built plain library.
        std::fs::write(&suffixed_path, b"stale-old-cdylib").expect("write stale suffixed");
        std::fs::write(&plain_path, b"fresh-new-cdylib").expect("write fresh plain");

        let resolved = stage_built_library(&root, CRATE_NAME, toolchain);
        assert_eq!(resolved, suffixed_path);
        assert_eq!(
            std::fs::read(&suffixed_path).expect("read refreshed suffixed"),
            b"fresh-new-cdylib",
            "stale suffixed @toolchain library must be overwritten by newer plain library"
        );

        let leftover_tmps: Vec<_> = std::fs::read_dir(&root)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".tmp"))
            })
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "stage_built_library left temp files behind: {leftover_tmps:?}"
        );

        // When only the suffixed copy exists (e.g. emitted directly by dylint-link),
        // it is accepted as-is.
        std::fs::remove_file(&plain_path).expect("remove plain copy");
        let fallback = stage_built_library(&root, CRATE_NAME, toolchain);
        assert_eq!(fallback, suffixed_path);
        assert_eq!(
            std::fs::read(&suffixed_path).expect("read suffixed fallback"),
            b"fresh-new-cdylib"
        );

        // When neither exists, fail loudly.
        std::fs::remove_file(&suffixed_path).expect("remove suffixed copy");
        let missing = std::panic::catch_unwind(|| {
            stage_built_library(&root, CRATE_NAME, toolchain);
        })
        .expect_err("missing both plain and suffixed libraries must panic");
        assert!(
            panic_message(&*missing).contains("expected built lint library"),
            "unexpected missing-library panic"
        );
    }

    fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
        if let Some(msg) = payload.downcast_ref::<&str>() {
            (*msg).to_owned()
        } else if let Some(msg) = payload.downcast_ref::<String>() {
            msg.clone()
        } else {
            "<non-string panic payload>".to_owned()
        }
    }
}
