use crate::common::*;
use soldr_cli::core::CommandEnvExt as _;
use std::{
    fs,
    io::Read,
    path::Path,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

fn successful_tool_script() -> &'static str {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        "@echo off\nexit /b 0\n"
    } else {
        "#!/bin/sh\nexit 0\n"
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).into()).collect()
}

/// How long an *uncancelled* sibling lint child would run for
/// (soldr#1876).
///
/// This is the negative signal: if cancellation regresses, the run takes at
/// least this long. It is deliberately far above
/// [`SIBLING_CANCEL_BUDGET_SECS`] so the two outcomes cannot be confused on a
/// loaded runner. Raising it costs nothing on the passing path — the siblings
/// are killed almost immediately — and only lengthens an already-failing run.
const SIBLING_SLEEP_SECS: u32 = 30;

/// Budget for `lint deps` spawn + fail + cancel, with front-door startup
/// already subtracted (soldr#2605).
///
/// It used to bound the *whole* invocation, startup included, and so had to
/// "leave room for soldr startup" -- but startup is the dominant and most
/// variable term. Measured on a Windows host: 5.9s warm, 13.7s on a cold
/// broker/daemon start, and over 15s when the run also paid a rustup
/// bootstrap, all with cancellation working correctly. The budget was mostly
/// reporting runner weather.
///
/// Excluding startup makes the number mean one thing. The work it now bounds
/// runs ~1-2s normally and would run ~[`SIBLING_SLEEP_SECS`] if cancellation
/// regressed, so this sits between two outcomes rather than inside the spread
/// of one. The previous 5 s against a 10 s sleep flaked on
/// `target-run x86_64-pc-windows-msvc` at 5.247 s.
const SIBLING_CANCEL_BUDGET_SECS: u64 = 15;

/// Front-door startup time, from the child's `SOLDR_STARTUP_TRACE` lines
/// (soldr#2605).
///
/// `soldr_exited` is the parent's *whole* runtime: getting soldr running,
/// plus the `lint deps` work this test actually bounds. Measured on a Windows
/// host, the first half alone ran 5.9s warm, 13.7s on a cold broker/daemon
/// start, and past 15s when the run also paid a rustup bootstrap — against a
/// 15s budget. So the budget was mostly measuring how busy the runner was,
/// and a slow-start failure was indistinguishable from the cancellation
/// regression this test exists to catch.
///
/// Subtracting this leaves spawn + fail + cancel, which is the quantity the
/// budget was always meant to bound. Returns zero when no trace line is
/// present — soldr died before the front door, and the assertion falls back
/// to bounding the whole run, which is the old behaviour.
///
/// Scope: the traced window ends at `clap_parse`, so this covers front-door
/// startup *including* broker bringup — `broker_image_hash` alone reached
/// 9.5s and a front-door total of 15.9s on CI job 97063065040 — but not a
/// rustup bootstrap, which the children pay later during toolchain
/// resolution. CI hosts arrive with rustup installed, so broker bringup is
/// the term that actually contaminates this budget there.
fn front_door_startup(stderr: &str) -> Duration {
    stderr
        .lines()
        .filter(|line| line.contains("soldr front-door:"))
        .filter_map(|line| line.rsplit_once("total_ms="))
        .filter_map(|(_, tail)| tail.split_whitespace().next())
        .filter_map(|value| value.parse::<u64>().ok())
        .max()
        .map(Duration::from_millis)
        .unwrap_or_default()
}

fn dependency_failure_script() -> &'static str {
    // `ping -n <N>` waits N-1 intervals, so N = SIBLING_SLEEP_SECS + 1.
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        const _: () = assert!(SIBLING_SLEEP_SECS == 30);
        "@echo off\nif \"%~1\"==\"metadata\" exit /b 0\nif \"%~1\"==\"audit\" exit /b 9\nping -n 31 127.0.0.1 > nul\nexit /b 0\n"
    } else {
        const _: () = assert!(SIBLING_SLEEP_SECS == 30);
        "#!/bin/sh\nif [ \"$1\" = metadata ]; then exit 0; fi\nif [ \"$1\" = audit ]; then exit 9; fi\nsleep 30\n"
    }
}

#[test]
fn lint_deps_runs_all_tools_without_compiler_cache() {
    let root = unique_temp_dir("lint-deps");
    let log = root.join("cargo.log");
    let cargo = install_logging_fake_cargo(&log);
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    for subcommand in ["deny", "audit", "machete"] {
        let tool = fake_script_path(&tools, &format!("cargo-{subcommand}"));
        write_fake_script(&tool, successful_tool_script());
    }

    let output = isolated_soldr_command()
        .args(["lint", "deps"])
        .current_dir(&root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, cargo)
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(&tools))
        .output()
        .expect("run soldr lint deps");

    assert!(
        output.status.success(),
        "lint deps failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let invocations = read_logged_cargo_invocations(&log);
    for expected in [
        vec!["deny".to_string(), "check".to_string()],
        vec!["audit".to_string()],
        vec!["machete".to_string()],
    ] {
        // soldr#2589: on a miss, include soldr's stderr — it carries the
        // per-leg `lint deps: `cargo <sub>` (pid N) exited with <status>`
        // telemetry that distinguishes a child that ran but whose log
        // vanished from a leg that never ran yet reported success.
        assert!(
            invocations.contains(&expected),
            "expected dependency check {expected:?}; got {invocations:?}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("cache daemon"),
        "dependency-only lint must not start the compiler cache"
    );
}

/// soldr#2589, reader half: a claimed slot whose `line.txt` is blank must be
/// a hard error, not a shrug.
///
/// The 2026-08-17 recurrence lost the `machete` invocation with every process
/// exiting 0 — the writer's `if not exist` guard passes for a 0-byte file and
/// `Ok("")` fell straight through to the terminal blank-line filter, so the
/// line vanished with no signal anywhere. Blank means the writer claimed the
/// slot and lost the content; that is a defect, not an empty invocation.
#[test]
#[should_panic(expected = "blank line.txt")]
fn blank_fake_cargo_slot_is_a_hard_error() {
    let root = unique_temp_dir("lint-blank-slot");
    let log = root.join("cargo.log");
    let slot = root.join("cargo.log.d").join("00000000_1_1");
    fs::create_dir_all(&slot).expect("create fake slot");
    fs::write(slot.join("line.txt"), "").expect("write blank slot line");

    let _ = read_logged_cargo_invocations(&log);
}

/// The companion to [`blank_fake_cargo_slot_is_a_hard_error`]: a populated
/// slot still reads back as exactly one invocation, split on the unit
/// separator.
#[test]
fn populated_fake_cargo_slot_reads_back_as_one_invocation() {
    let root = unique_temp_dir("lint-slot-readback");
    let log = root.join("cargo.log");
    let slot = root.join("cargo.log.d").join("00000000_1_1");
    fs::create_dir_all(&slot).expect("create fake slot");
    fs::write(slot.join("line.txt"), "deny\u{1f}check\r\n").expect("write slot line");

    assert_eq!(
        read_logged_cargo_invocations(&log),
        vec![strings(&["deny", "check"])],
    );
}

/// soldr#2589, writer half: concurrent fake-cargo children must each land
/// exactly one readable line.
///
/// `lint deps` runs deny/audit/machete in parallel, and every sighting of this
/// flake has been one of those three lines going missing. This is the same
/// shape with more contenders — and it **reproduces the bug**, which nothing
/// else ever did: at this width it failed 2 runs in 12 against the unfixed
/// slot root, and 0 in 24 with the fix, turning a roughly-once-per-20-CI-runs
/// flake into a sub-second local experiment.
///
/// The width is load-bearing. The collision needs two children to reach
/// `mkdir` before *either* has created the shared parent, so the pair at risk
/// is the first two to start; more writers means more chances that two of them
/// land in that window, not merely more writes. Lowering this to make a lane
/// green would delete the only reliable repro this issue has had.
#[test]
fn concurrent_fake_cargo_writers_each_land_one_line() {
    const WRITERS: usize = 32;

    let root = unique_temp_dir("lint-slot-concurrency");
    let log = root.join("cargo.log");
    let cargo = install_logging_fake_cargo(&log);

    let children: Vec<_> = (0..WRITERS)
        .map(|index| {
            let tag = format!("--writer{index}");
            std::process::Command::new(&cargo)
                .args(["check", tag.as_str()])
                .spawn()
                .expect("spawn fake cargo writer")
        })
        .collect();
    for mut child in children {
        let status = child.wait().expect("wait for fake cargo writer");
        assert!(
            status.success(),
            "fake cargo writer exited with {status} (97 = the slot write never landed)"
        );
    }

    let invocations = read_logged_cargo_invocations(&log);
    assert_eq!(
        invocations.len(),
        WRITERS,
        "expected one line per writer; got {invocations:?}"
    );
    for index in 0..WRITERS {
        let tag = format!("--writer{index}");
        let expected = strings(&["check", tag.as_str()]);
        assert!(
            invocations.contains(&expected),
            "writer {index} lost its line; got {invocations:?}"
        );
    }
}

fn build_lint_rust_command(
    root: &Path,
    workspace: &Path,
    log: &Path,
    tools: &Path,
) -> std::process::Command {
    let cargo = install_logging_fake_cargo(log);
    fs::create_dir_all(tools).expect("create fake tool dir");
    let dylint = fake_script_path(tools, "cargo-dylint");
    let dylint_link = fake_script_path(tools, "dylint-link");
    write_fake_script(&dylint_link, successful_tool_script());
    let dylint_nightly = soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    let dylint_date = dylint_nightly
        .strip_prefix("nightly-")
        .expect("DYLINT_DRIVER_NIGHTLY must be a dated nightly channel");
    let dylint_channel = format!("{dylint_nightly}-{}", soldr_cli::pyo3_detect::host_triple());
    let dylint_release = "1.89.0-nightly";
    let dylint_commit = "0123456789abcdef0123456789abcdef01234567";
    let dylint_identity = format!("{dylint_channel}|{dylint_release}|{dylint_commit}");
    let driver_root = root.join("drivers");
    let driver = fake_script_path(&driver_root.join(&dylint_channel), "dylint-driver");
    fs::create_dir_all(driver.parent().expect("driver parent"))
        .expect("create prebuilt driver dir");
    let dylint_version = soldr_cli::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .expect("cargo-dylint must have a registry pin");
    let driver_script = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        format!("@echo off\necho dylint-driver {dylint_version}\nexit /b 0\n")
    } else {
        format!("#!/bin/sh\nprintf 'dylint-driver {dylint_version}\\n'\n")
    };
    write_fake_script(&driver, &driver_script);
    write_fake_script(
        &dylint,
        &driver_script.replace("dylint-driver", "cargo-dylint"),
    );
    let rustc = install_versioned_fake_rustc(&format!(
        "rustc {dylint_release} ({dylint_commit} {dylint_date})"
    ));

    let mut command = isolated_soldr_command();
    command
        .args([
            "--no-cache",
            "lint",
            "rust",
            "--check",
            "--package",
            "soldr-cli",
        ])
        .current_dir(workspace)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        // soldr#3203: a no-cache run prepares the target directory Cargo will
        // use, which from this crate is the repository's own `target/` -- the
        // tree this test suite is running out of. Give the fake build its own.
        .env_key(soldr_cli::core::EnvKey::CargoTargetDir, root.join("target"))
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, cargo)
        .env_key(soldr_cli::core::EnvKey::SoldrTestRustcBin, rustc)
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredToolchain,
            dylint_channel,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcRelease,
            dylint_release,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintConfiguredRustcCommitHash,
            dylint_commit,
        )
        .env_key(
            soldr_cli::core::EnvKey::SoldrDylintPreparedIdentity,
            dylint_identity,
        )
        .env_key(soldr_cli::core::EnvKey::DylintDriverPath, driver_root)
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(tools));
    command
}

#[test]
fn lint_rust_uses_canonical_commands_without_a_redundant_check() {
    let root = unique_temp_dir("lint-rust");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("create isolated fixture workspace");
    pin_lint_toolchain(&workspace);
    fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write minimal workspace manifest");
    let log = root.join("cargo.log");
    let tools = root.join("tools");

    let output = build_lint_rust_command(&root, &workspace, &log, &tools)
        .output()
        .expect("run soldr lint rust");

    assert!(
        output.status.success(),
        "lint rust failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_lint_rust_invocations(&log);
}

/// forge-ci/soldr#5484: when a parent/ambient directory contains a `.git`
/// marker and unrelated `.sh` files (or even when the workspace itself has
/// `.sh` files), `soldr lint rust` must ignore them and never invoke `uv` /
/// `shellcheck`.
#[test]
fn lint_rust_ignores_ambient_parent_shell_scripts_and_never_invokes_shellcheck() {
    let parent = unique_temp_dir("lint-rust-ambient-sh");
    fs::create_dir_all(parent.join(".git")).expect("create ambient parent .git");
    fs::create_dir_all(parent.join("ambient_scripts")).expect("create ambient scripts dir");
    for index in 0..8 {
        fs::write(
            parent
                .join("ambient_scripts")
                .join(format!("unrelated_{index}.sh")),
            "#!/bin/sh\necho $UNQUOTED_AMBIENT_VAR\n",
        )
        .expect("write ambient shell script");
    }
    let workspace = parent.join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace dir");
    pin_lint_toolchain(&workspace);
    fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write workspace manifest");
    fs::write(
        workspace.join("workspace_script.sh"),
        "#!/bin/sh\necho $UNQUOTED_WORKSPACE_VAR\n",
    )
    .expect("write workspace shell script");

    let log = parent.join("cargo.log");
    let tools = parent.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    let trap_script = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        "@echo off\necho unexpected uv/shellcheck invocation: %* 1>&2\nexit /b 99\n"
    } else {
        "#!/bin/sh\nprintf 'unexpected uv/shellcheck invocation: %s\\n' \"$*\" >&2\nexit 99\n"
    };
    let trap_uv = fake_script_path(&tools, "uv");
    write_fake_script(&trap_uv, trap_script);
    let trap_shellcheck = fake_script_path(&tools, "shellcheck");
    write_fake_script(&trap_shellcheck, trap_script);

    let output = build_lint_rust_command(&parent, &workspace, &log, &tools)
        .output()
        .expect("run soldr lint rust with ambient shell scripts");

    assert!(
        output.status.success(),
        "soldr lint rust must never invoke uv/shellcheck or walk ambient shell scripts\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_lint_rust_invocations(&log);
}

/// soldr#5950: uncached `soldr lint` runs Clippy and Dylint together. Clippy
/// holds its Cargo build lock below the shared target root, and Dylint, which
/// writes none of Clippy's outputs, must still start.
///
/// The fake Clippy stays alive while this process holds the lock for it. The
/// Dylint step runs `cargo-dylint --version` before its target preflight, so
/// that fake waits for the lock and fixes the order of the two. The real
/// tools are covered by `tests/lint_dylint_acceptance.sh`.
#[test]
fn uncached_lint_starts_dylint_while_clippy_holds_its_build_lock() {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    const PATIENCE: Duration = Duration::from_secs(20);
    let root = unique_temp_dir("lint-rust-uncached-lock");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace dir");
    pin_lint_toolchain(&workspace);
    fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write workspace manifest");
    let tools = root.join("tools");
    let mut command = build_lint_rust_command(&root, &workspace, &root.join("cargo.log"), &tools);
    let cargo = fake_script_path(&tools, "cargo");
    write_fake_script(
        &cargo,
        &r#"#!/bin/sh
case "$1" in
  clippy)
    : > "@ROOT@/clippy.started"
    waited=0
    while [ ! -e "@ROOT@/unlocked" ] && [ "$waited" -lt 600 ]; do
      sleep 0.1
      waited=$((waited + 1))
    done
    ;;
  dylint) : > "@ROOT@/dylint.started" ;;
esac
exit 0
"#
        .replace("@ROOT@", &root.display().to_string()),
    );
    let version = soldr_cli::fetch::known_tools::lookup_by_crate("cargo-dylint")
        .and_then(|spec| spec.pinned_version)
        .expect("cargo-dylint must have a registry pin");
    write_fake_script(
        &fake_script_path(&tools, "cargo-dylint"),
        &r#"#!/bin/sh
waited=0
while [ ! -e "@ROOT@/locked" ] && [ "$waited" -lt 200 ]; do
  sleep 0.1
  waited=$((waited + 1))
done
echo "cargo-dylint @VERSION@"
"#
        .replace("@ROOT@", &root.display().to_string())
        .replace("@VERSION@", version),
    );
    command
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrLintParallelism);

    let mut child = tracked_child::spawn_tracked(&mut command).expect("spawn soldr lint rust");
    let mut wait_for = |marker: &str| {
        let started = Instant::now();
        while !root.join(marker).exists() && started.elapsed() < PATIENCE {
            if child.try_status().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        root.join(marker).exists()
    };
    let clippy_started = wait_for("clippy.started");
    let profile = root.join("target/debug");
    fs::create_dir_all(&profile).expect("create profile dir");
    let lock = fs::File::create(profile.join(".cargo-build-lock")).expect("create build lock");
    kernal_api::fs_lock_exclusive(&lock).expect("hold the build lock for Clippy");
    fs::write(root.join("locked"), "").expect("let Dylint continue");
    let overlapped = wait_for("dylint.started");
    drop(lock);
    fs::write(root.join("unlocked"), "").expect("release Clippy");

    let output = child.wait_bounded(Duration::from_secs(120));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(clippy_started, "Clippy never started:\n{stderr}");
    assert!(
        !output.timed_out && output.status.is_some_and(|status| status.success()),
        "uncached lint failed while Clippy held its build lock ({}):\n{stderr}",
        output.disposition()
    );
    // A host with little memory or few CPUs plans one check at a time.
    if stderr.contains("2 of 2 checks at once") {
        assert!(overlapped, "Dylint waited for Clippy's lock:\n{stderr}");
    }
}

fn assert_lint_rust_invocations(log: &Path) {
    let mut invocations = read_logged_cargo_invocations(log)
        .into_iter()
        .filter(|args| {
            args.first()
                .is_none_or(|subcommand| subcommand != "metadata")
        });
    assert_eq!(
        invocations.next(),
        Some(strings(&[
            "fmt",
            "--all",
            "--package",
            "soldr-cli",
            "--",
            "--check"
        ])),
    );
    // Clippy and Dylint run concurrently after formatting. Explicit `--package`
    // scopes the lint to that package without adding a contradictory
    // `--workspace` flag (soldr#5132).
    let mut checks: Vec<_> = invocations.collect();
    checks.sort();
    assert_eq!(
        checks,
        vec![
            strings(&[
                "clippy",
                "--package",
                "soldr-cli",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ]),
            strings(&[
                "dylint",
                "--all",
                "--",
                "--package",
                "soldr-cli",
                "--all-targets",
            ]),
        ],
        "lint rust must use its canonical fmt/clippy/dylint pipeline"
    );
}

#[test]
fn dependency_failure_cancels_sibling_lint_children() {
    let root = unique_temp_dir("lint-deps-cancel");
    let tools = root.join("tools");
    fs::create_dir_all(&tools).expect("create fake tool dir");
    for subcommand in ["deny", "audit", "machete"] {
        let tool = fake_script_path(&tools, &format!("cargo-{subcommand}"));
        write_fake_script(&tool, successful_tool_script());
    }
    let cargo = fake_script_path(&tools, "cargo");
    write_fake_script(&cargo, dependency_failure_script());

    let mut child = isolated_soldr_command()
        .args(["lint", "deps"])
        .current_dir(&root)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, cargo)
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(&tools))
        // soldr#2605: lets the assertions below subtract startup from
        // the measured window. Same mechanism cli_daemon_lifecycle.rs
        // already uses; costs a few stderr lines this test captures anyway.
        .env_key(soldr_cli::core::EnvKey::SoldrStartupTrace, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn failing soldr lint deps");

    // Drain both pipes on their own threads. A single-threaded read would
    // deadlock against a child that fills the other pipe's buffer, and the
    // EOF instant is a measurement here, not just cleanup.
    let started = Instant::now();
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_drain = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buffer);
        (buffer, Instant::now())
    });
    let stderr_drain = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buffer);
        (buffer, Instant::now())
    });

    let status = child.wait().expect("wait for failing soldr lint deps");
    let soldr_exited = started.elapsed();
    let (stdout_bytes, stdout_eof) = stdout_drain.join().expect("join stdout drain");
    let (stderr_bytes, stderr_eof) = stderr_drain.join().expect("join stderr drain");
    let last_holder = stdout_eof.max(stderr_eof).duration_since(started);
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    assert_eq!(
        status.code(),
        Some(9),
        "the failing dependency check's exit code must propagate\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&stdout_bytes),
    );

    // soldr#2605: these two budgets used to be one. `Command::output()` reads
    // both pipes to EOF *before* reaping, so its elapsed time is
    // `max(soldr exit, last descendant holding the inherited stdio)` — and a
    // 31 s failure could mean either "cancellation never interrupted the
    // sleeping sibling" or "cancellation worked and something outlived it
    // still holding the pipe". Both produced the same panic, so five
    // sightings could not be told apart. Measured separately, the failure
    // names itself.
    // soldr#2605: bound the work, not the startup. `soldr_exited` includes
    // getting soldr running, which measured 5.9s warm and 13.7s cold on a
    // Windows host — up to 91% of the budget with cancellation working
    // perfectly. Subtracting it makes the gap real in both directions:
    // spawn+fail+cancel runs ~1-2s normally and ~30s if cancellation
    // regresses, so a 15s bound now sits between two outcomes instead of
    // inside the noise of one.
    let startup = front_door_startup(&stderr);
    let cancel_window = soldr_exited.saturating_sub(startup);
    assert!(
        cancel_window < Duration::from_secs(SIBLING_CANCEL_BUDGET_SECS),
        "dependency failure must cancel sibling lint children promptly: \
         spawn+fail+cancel took {cancel_window:?} (soldr ran {soldr_exited:?} \
         total, of which {startup:?} was front-door startup), and an \
         uncancelled sibling would have slept {SIBLING_SLEEP_SECS}s \
         (soldr#1876). Startup is already excluded, so this is the \
         cancellation path failing, not a slow runner and not a leaked \
         descendant.\nstderr:\n{stderr}"
    );
    assert!(
        last_holder.saturating_sub(startup) < Duration::from_secs(SIBLING_CANCEL_BUDGET_SECS),
        "soldr exited in {soldr_exited:?} but its inherited stdio stayed open \
         for {last_holder:?} ({startup:?} of that was front-door startup): \
         cancellation returned while a descendant outlived it holding the \
         pipe (soldr#2605). The sibling's fake cargo redirects only stdout, \
         so its `sleep`/`ping` grandchild inherits this stderr for the full \
         {SIBLING_SLEEP_SECS}s. Look for a descendant outside the killed \
         tree, not at the cancellation logic.\nstderr:\n{stderr}"
    );
}

// ---- soldr#3958: `SOLDR_PORCELAIN=1 soldr lint` and the declared step list ----

const LINT_NOISE_MARKER: &str = "LINT_PASSING_STEP_NOISE_3958";
const LINT_FMT_DIFF: &str = "Diff in src/lib.rs:1:";

/// A fake cargo whose `fmt` step fails with a rustfmt-style diff when
/// `fail_fmt`, and whose every other step prints a noise line and passes.
fn porcelain_lint_cargo_script(fail_fmt: bool) -> String {
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        let fmt = if fail_fmt {
            format!("echo {LINT_FMT_DIFF}\r\necho -fn  a(){{}}\r\necho +fn a() {{}}\r\nexit /b 1")
        } else {
            "exit /b 0".to_string()
        };
        format!(
            "@echo off\r\nif \"%~1\"==\"metadata\" exit /b 0\r\nif \"%~1\"==\"fmt\" (\r\n{fmt}\r\n)\r\necho {LINT_NOISE_MARKER}\r\nexit /b 0\r\n"
        )
    } else {
        let fmt = if fail_fmt {
            format!("printf '%s\\n' '{LINT_FMT_DIFF}' '-fn  a(){{}}' '+fn a() {{}}'; exit 1")
        } else {
            "printf '%s\\n' '{NOISE}'; exit 0".replace("{NOISE}", LINT_NOISE_MARKER)
        };
        format!(
            "#!/bin/sh\nif [ \"$1\" = metadata ]; then exit 0; fi\nif [ \"$1\" = fmt ]; then {fmt}; fi\nprintf '%s\\n' '{LINT_NOISE_MARKER}'\nexit 0\n"
        )
    }
}

/// `extra` follows `lint rust`; the verify-only contract passes `--check`.
fn run_porcelain_lint(
    label: &str,
    fail_fmt: bool,
    extra: &[&str],
) -> (std::process::Output, PathBuf) {
    let root = unique_temp_dir(label);
    let workspace = root.join("workspace");
    fs::create_dir_all(workspace.join("src")).expect("workspace source dir");
    pin_lint_toolchain(&workspace);
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"lint_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [workspace]\n\n[workspace.metadata.soldr.lint]\nsteps = [\"fmt\", \"clippy\"]\n",
    )
    .expect("manifest");
    fs::write(workspace.join("src/lib.rs"), "pub fn a() {}\n").expect("source");
    let tool_dir = root.join("tool");
    fs::create_dir_all(&tool_dir).expect("tool dir");
    let cargo = fake_script_path(&tool_dir, "cargo");
    write_fake_script(&cargo, &porcelain_lint_cargo_script(fail_fmt));
    let output = isolated_soldr_command()
        .args(["--no-cache", "lint", "rust"])
        .args(extra)
        .current_dir(&workspace)
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        // The fixture runs outside CI mode, where a build volume under 5 GiB
        // free blocks the build; a runner's small workspace pool must not
        // decide what a lint-output test sees.
        .env_key(soldr_cli::core::EnvKey::SoldrTargetBlockFreeGb, "0")
        .env_key(soldr_cli::core::EnvKey::SoldrPorcelain, "1")
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(soldr_cli::core::EnvKey::CargoTargetDir, root.join("target"))
        .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
        .output()
        .expect("run soldr lint");
    (output, root)
}

#[test]
fn porcelain_lint_success_prints_exactly_one_summary_line() {
    let (output, _root) = run_porcelain_lint("lint-porcelain-ok", false, &["--check"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(stdout.lines().count(), 1, "stdout:\n{stdout}");
    assert!(!stdout.contains(LINT_NOISE_MARKER) && !stderr.contains(LINT_NOISE_MARKER));
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    assert_eq!(report["status"], "ok");
    assert_eq!(report["exit_code"], 0);
    // soldr#4010: a passing line carries no steps; they live in the log.
    assert!(report.get("steps").is_none(), "{report}");
    let log = fs::read_to_string(report["log_path"].as_str().expect("log_path")).expect("log");
    assert!(
        log.contains(LINT_NOISE_MARKER),
        "the folded output lives in the log:\n{log}"
    );
    assert_eq!(step_names(&log), vec!["fmt", "clippy"]);
}

/// Step names in the order the lint log recorded them.
fn step_names(log: &str) -> Vec<String> {
    log.lines()
        .filter_map(|line| line.strip_prefix("# --- step "))
        .filter_map(|rest| rest.split(':').next())
        .map(str::to_string)
        .collect()
}

#[test]
fn porcelain_lint_failure_shows_the_fmt_diff_in_full() {
    let (output, _root) = run_porcelain_lint("lint-porcelain-fmt", true, &["--check"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains(LINT_FMT_DIFF),
        "the diff is never folded:\n{stderr}"
    );
    assert_eq!(stdout.lines().count(), 1, "stdout:\n{stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    assert_eq!(report["status"], "failed");
    assert_eq!(report["summary"]["status"], "failed");
    assert_eq!(report["failed_step"], "fmt");
    assert_eq!(report["exit_code"], 1);
    assert_eq!(
        report["steps"].as_array().map(Vec::len),
        Some(1),
        "lint stops at the failing step"
    );
}

#[test]
fn porcelain_lint_formats_in_place_before_the_fmt_check() {
    // soldr#4006: outside CI and without `--check`, a formatting pass runs
    // first, so formatting alone never fails the lint.
    let (output, _root) = run_porcelain_lint("lint-porcelain-fix", false, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "stdout:\n{stdout}");
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    let log = fs::read_to_string(report["log_path"].as_str().expect("log_path")).expect("log");
    let names = step_names(&log);
    assert_eq!(names, vec!["fmt-fix", "fmt", "clippy"]);
}

#[test]
fn declared_lint_extra_runs_soldr_cargo_in_strict_mode() {
    let root = unique_temp_dir("lint-extra-strict-cargo");
    fs::create_dir_all(root.join("src")).expect("workspace source dir");
    let soldr = toml::Value::String(soldr_bin().to_string_lossy().into_owned());
    pin_lint_toolchain(&root);
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"lint_extra_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\n[workspace.metadata.soldr.lint]\nsteps = [\"fmt\"]\n\
             extra = [[{soldr}, \"cargo\", \"metadata\", \"--no-deps\", \"--format-version\", \"1\"]]\n"
        ),
    )
    .expect("manifest");
    fs::write(root.join("src/lib.rs"), "pub fn a() {}\n").expect("source");
    for porcelain in ["0", "1"] {
        let log = root.join(format!("cargo-{porcelain}.log"));
        let cargo = install_logging_fake_cargo(&log);
        let output = isolated_soldr_command()
            .args(["--no-cache", "lint", "rust", "--check"])
            .current_dir(&root)
            .env_key(soldr_cli::core::EnvKey::SoldrPorcelain, porcelain)
            .env_key(soldr_cli::core::EnvKey::SoldrReentrancyGuard, "strict")
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root.join("cache"))
            .env_key(soldr_cli::core::EnvKey::SoldrTestCargoBin, &cargo)
            .output()
            .expect("run soldr lint");
        assert!(
            output.status.success(),
            "porcelain={porcelain}, stdout: {}, stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let invocations = read_logged_cargo_invocations(&log);
        let metadata = strings(&["metadata", "--no-deps", "--format-version", "1"]);
        assert_eq!(
            invocations.iter().filter(|args| **args == metadata).count(),
            1,
            "porcelain={porcelain}: {invocations:?}"
        );
    }
}

/// Downloads the pinned Python lint tools into uv's cache on a cold run.
#[test]
#[ignore = "requires uv and access to the pinned Python packages"]
fn python_lint_checks_and_repairs_real_fixtures() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("fixture root");
    let lint = |args: &[&str]| {
        isolated_soldr_command()
            .args(["--no-cache", "lint"])
            .args(args)
            .current_dir(root.path())
            .env_remove_key(soldr_cli::core::EnvKey::Ci)
            .output()
            .expect("run Python lint")
    };
    assert!(
        lint(&["python"]).status.success(),
        "empty repo without Python files should skip"
    );
    let source = root.path().join("fixture.py");
    fs::write(&source, "value: int = \"wrong\"\n").expect("source");
    let no_pyproject = lint(&[]);
    let no_pyproject_log = format!(
        "{}{}",
        String::from_utf8_lossy(&no_pyproject.stdout),
        String::from_utf8_lossy(&no_pyproject.stderr)
    );
    assert!(
        !no_pyproject.status.success() && no_pyproject_log.contains("reportAssignmentType"),
        "pyrighter should run by default on Python files even without pyproject.toml:\n{no_pyproject_log}"
    );
    fs::write(
        root.path().join("pyproject.toml"),
        "[tool.ruff]\nline-length = 88\n[tool.pyrighter]\ntypeCheckingMode = \"basic\"\n",
    )
    .expect("pyproject");
    // `--check` and `CI=1` stay strictly read-only and report style + type errors without mutating.
    for (code, diagnostic) in [
        (
            "import sys\nimport os\n\nprint(os.name, sys.platform)\n",
            "I001",
        ),
        ("value=1\n", "Would reformat"),
        ("value: int = \"wrong\"\n", "reportAssignmentType"),
    ] {
        fs::write(&source, code).expect("source");
        let output = lint(&["--check"]);
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success() && log.contains(diagnostic),
            "expected --check failure containing {diagnostic}:\n{log}"
        );
        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            code,
            "--check must not mutate fixture.py"
        );
    }

    // `CI=1` without `--check` also stays strictly read-only.
    let messy = "import sys\nimport os\n\nprint( os.name,sys.platform )\n";
    fs::write(&source, messy).expect("source");
    let ci_run = isolated_soldr_command()
        .args(["--no-cache", "lint"])
        .current_dir(root.path())
        .env_key(soldr_cli::core::EnvKey::Ci, "1")
        .output()
        .expect("run Python lint in CI");
    assert!(
        !ci_run.status.success(),
        "CI=1 must fail on unformatted code"
    );
    assert_eq!(
        fs::read_to_string(&source).unwrap(),
        messy,
        "CI=1 must not mutate fixture.py"
    );

    // Local `soldr lint` (no --check, CI unset) automatically sorts imports + Black-formats in place.
    let auto_fixed = lint(&[]);
    assert!(auto_fixed.status.success(), "{auto_fixed:?}");
    assert_eq!(
        fs::read_to_string(&source).unwrap(),
        "import os\nimport sys\n\nprint(os.name, sys.platform)\n",
    );
    assert!(lint(&["--check"]).status.success());

    // Unfixable lint errors and type errors STILL fail plain local `soldr lint` after formatting.
    fs::write(&source, "value: int = \"wrong\"\n").expect("type error source");
    let type_err = lint(&[]);
    let type_err_log = format!(
        "{}{}",
        String::from_utf8_lossy(&type_err.stdout),
        String::from_utf8_lossy(&type_err.stderr)
    );
    assert!(
        !type_err.status.success() && type_err_log.contains("reportAssignmentType"),
        "type errors must still fail local auto-fixing lint:\n{type_err_log}"
    );
}

#[test]
fn python_lint_runs_pyrighter_by_default_and_passes_with_deps_from_pyproject() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("fixture root");
    fs::create_dir_all(root.path().join(".git")).expect("Git worktree marker");
    fs::write(
        root.path().join("test_fixture.py"),
        "import pytest\nimport yaml\n\n\ndef test_ok() -> None:\n    assert pytest is not None\n    assert yaml.safe_load(\"a: 1\") == {\"a\": 1}\n",
    )
    .expect("source");
    let log_path = root.path().join("uv.log");
    let uv = fake_script_path(root.path(), "uv");
    let script = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        format!(
            "@echo off\necho %*>> \"{}\"\nexit /b 0\n",
            log_path.display()
        )
    } else {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log_path.display()
        )
    };
    write_fake_script(&uv, &script);

    let run_python_lint = |args: &[&str]| {
        let _ = fs::remove_file(&log_path);
        let output = isolated_soldr_command()
            .args(["--no-cache", "lint"])
            .args(args)
            .current_dir(root.path())
            .env_remove_key(soldr_cli::core::EnvKey::Ci)
            .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(root.path()))
            .output()
            .expect("run Python lint");
        assert!(output.status.success(), "{output:?}");
        fs::read_to_string(&log_path).expect("uv log")
    };

    // Case 0: no pyproject.toml and no Cargo.toml -> plain `soldr lint` runs pyrighter without --project.
    let no_pyproject_log = run_python_lint(&[]);
    assert!(
        no_pyproject_log.contains(
            "tool run --isolated --from https://github.com/forge-ci/pyrighter/releases/download/v0.6.0/pyrighter-0.6.0-py3-none-any.whl pyrighter --threads"
        ),
        "expected default pyrighter without pyproject.toml in uv log:\n{no_pyproject_log}"
    );
    assert!(
        !no_pyproject_log.contains("--project"),
        "should omit --project when no pyproject.toml/pyrightconfig.json exists:\n{no_pyproject_log}"
    );

    // Case 1: explicit `[tool.soldr.lint.pyrighter].with` (and legacy `basedpyright.with`)
    // propagates every `--with` dep to default `pyrighter`.
    fs::write(
        root.path().join("pyproject.toml"),
        "[tool.ruff]\nline-length = 88\n\
         [tool.basedpyright]\ntypeCheckingMode = \"basic\"\n\
         [tool.soldr.lint.basedpyright]\nwith = [\"pytest>=8.0\", \"PyYAML\", \"types-PyYAML\"]\n",
    )
    .expect("pyproject with explicit legacy deps");
    let explicit_log = run_python_lint(&["python"]);
    assert!(
        explicit_log.contains(
            "tool run --isolated --from https://github.com/forge-ci/pyrighter/releases/download/v0.6.0/pyrighter-0.6.0-py3-none-any.whl --with pytest>=8.0 --with PyYAML --with types-PyYAML pyrighter --threads"
        ),
        "expected default pyrighter with explicit --with deps in uv log:\n{explicit_log}"
    );

    // Case 2: fallback extracts lightweight typing/test deps from `[dependency-groups]`
    // while omitting heavy packages like `matplotlib` or `soldr-maturin`.
    fs::write(
        root.path().join("pyproject.toml"),
        "[dependency-groups]\ndev = [\"soldr-maturin==1.14.1.post1\", \"pytest>=8.0\", \"types-PyYAML>=6.0,<7\", \"matplotlib>=3.10\"]\n\
         [tool.pyrighter]\ntypeCheckingMode = \"basic\"\n",
    )
    .expect("pyproject with dependency-groups fallback");
    let fallback_log = run_python_lint(&["python"]);
    assert!(
        fallback_log.contains(
            "tool run --isolated --from https://github.com/forge-ci/pyrighter/releases/download/v0.6.0/pyrighter-0.6.0-py3-none-any.whl --with pytest>=8.0 --with types-PyYAML>=6.0,<7 pyrighter --threads"
        ),
        "expected fallback pyrighter --with deps in uv log:\n{fallback_log}"
    );
    assert!(
        !fallback_log.contains("matplotlib") && !fallback_log.contains("soldr-maturin"),
        "heavy dev dependencies must not be passed to isolated pyrighter:\n{fallback_log}"
    );

    // Case 3: explicit `[workspace.metadata.soldr.lint.python.basedpyright]` still opts in to basedpyright.
    pin_lint_toolchain(root.path());
    fs::write(
        root.path().join("Cargo.toml"),
        "[workspace]\n[workspace.metadata.soldr.lint.python.basedpyright]\nversion = \"1.40.0\"\n",
    )
    .expect("Cargo.toml opting into basedpyright");
    let legacy_log = run_python_lint(&["python"]);
    assert!(
        legacy_log.contains(
            "tool run --isolated --from basedpyright==1.40.0 --with pytest>=8.0 --with types-PyYAML>=6.0,<7 basedpyright --threads"
        ),
        "expected explicit legacy basedpyright opt-in in uv log:\n{legacy_log}"
    );
}

fn fake_uv_exit_27(tools: &Path) {
    let uv = fake_script_path(tools, "uv");
    let script = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        "@echo off\necho %*\nexit /b 27\n"
    } else {
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nexit 27\n"
    };
    write_fake_script(&uv, script);
}

#[test]
fn python_lint_autofixes_locally_and_stays_read_only_under_check_and_ci() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("fixture root");
    let tools = kernal_api::fs::TemporaryDirectory::new().expect("fake tool bin dir");
    let nested = root.path().join("python");
    fs::create_dir_all(&nested).expect("nested directory");
    fs::create_dir_all(root.path().join(".git")).expect("Git worktree marker");
    fs::write(nested.join("module.py"), "value = 1\n").expect("Python source");
    fake_uv_exit_27(tools.path());

    // Under --check, CI=1, or SOLDR_FORGE_WORKER_BUILD=1, Ruff stays verify-only.
    let checked = isolated_soldr_command()
        .args(["--no-cache", "lint", "--check"])
        .current_dir(&nested)
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(tools.path()))
        .output()
        .expect("run Python lint --check");
    assert_eq!(checked.status.code(), Some(27), "{checked:?}");
    let checked_stdout = String::from_utf8_lossy(&checked.stdout);
    assert!(
        checked_stdout.contains(
            "tool run --isolated --from ruff==0.12.12 ruff format --force-exclude --check"
        ),
        "{checked:?}"
    );
    assert!(
        !checked_stdout.contains("--fix"),
        "--check must stay read-only: {checked_stdout}"
    );

    for env_key in [
        soldr_cli::core::EnvKey::Ci,
        soldr_cli::core::EnvKey::SoldrForgeWorkerBuild,
    ] {
        let out = isolated_soldr_command()
            .args(["--no-cache", "lint"])
            .current_dir(&nested)
            .env_remove_key(soldr_cli::core::EnvKey::Ci)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrForgeWorkerBuild)
            .env_key(env_key, "1")
            .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(tools.path()))
            .output()
            .expect("run Python lint read-only env");
        assert_eq!(out.status.code(), Some(27), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(
                "tool run --isolated --from ruff==0.12.12 ruff format --force-exclude --check"
            ),
            "{env_key:?}=1 must stay read-only: {out:?}"
        );
    }

    // Locally (no --check, CI unset), plain `soldr lint` auto-applies Ruff isort + format fixes.
    let local_autofix = isolated_soldr_command()
        .args(["--no-cache", "lint"])
        .current_dir(&nested)
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrForgeWorkerBuild)
        .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(tools.path()))
        .output()
        .expect("run local Python lint");
    assert_eq!(local_autofix.status.code(), Some(27), "{local_autofix:?}");
    assert!(
        String::from_utf8_lossy(&local_autofix.stdout).contains(
            "tool run --isolated --from ruff==0.12.12 ruff check --select I --fix --no-unsafe-fixes --force-exclude"
        ),
        "local `soldr lint` must auto-apply Ruff isort fix first: {local_autofix:?}"
    );
}

#[test]
fn python_lint_detects_python_files_by_default_and_honors_opt_outs() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("fixture root");
    let tools = kernal_api::fs::TemporaryDirectory::new().expect("fake tool bin dir");
    let nested = root.path().join("python");
    fs::create_dir_all(&nested).expect("nested directory");
    fs::create_dir_all(root.path().join(".git")).expect("Git worktree marker");
    fake_uv_exit_27(tools.path());
    let lint = |args: &[&str]| {
        isolated_soldr_command()
            .args(["--no-cache", "lint"])
            .args(args)
            .current_dir(&nested)
            .env_key(soldr_cli::core::EnvKey::Path, prepend_to_path(tools.path()))
            .output()
            .expect("run Python lint")
    };
    assert!(
        lint(&["python"]).status.success(),
        "repo with no Python files skips Python lint"
    );

    // Adding any Python file enables Ruff + pyrighter at the Git root even without pyproject.toml.
    fs::write(nested.join("module.py"), "value = 1\n").expect("Python source");
    let pyrighter_only = lint(&["--only", "pyrighter"]);
    assert_eq!(pyrighter_only.status.code(), Some(27), "{pyrighter_only:?}");
    assert!(
        String::from_utf8_lossy(&pyrighter_only.stdout)
            .contains("pyrighter-0.6.0-py3-none-any.whl"),
        "{pyrighter_only:?}"
    );

    // pyproject.toml opt-outs work without a Cargo.toml.
    fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint]\npython = false\n",
    )
    .expect("root pyproject python=false");
    assert!(lint(&[]).status.success(), "pyproject python=false");

    fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint]\npyrighter = false\n",
    )
    .expect("root pyproject pyrighter=false");
    assert!(
        lint(&["python", "--skip", "ruff"]).status.success(),
        "pyproject pyrighter=false should omit pyrighter"
    );

    fs::write(root.path().join("pyproject.toml"), "").expect("reset root pyproject");
    for opt_out in ["python = false\nsteps = [\"python\"]", "steps = []"] {
        pin_lint_toolchain(root.path());
        fs::write(
            root.path().join("Cargo.toml"),
            format!("[workspace]\n[workspace.metadata.soldr.lint]\n{opt_out}\n"),
        )
        .expect("manifest");
        assert!(lint(&[]).status.success(), "{opt_out}");
    }

    // Cargo.toml pyrighter-only opt-out disables pyrighter while keeping Ruff.
    fs::write(
        root.path().join("Cargo.toml"),
        "[workspace]\n[workspace.metadata.soldr.lint]\nsteps = [\"python\"]\n\
         [workspace.metadata.soldr.lint.python]\npyrighter = false\n",
    )
    .expect("manifest pyrighter=false");
    assert!(lint(&["--skip", "ruff"]).status.success());

    pin_lint_toolchain(&nested);
    fs::write(
        nested.join("Cargo.toml"),
        "[workspace]\n[workspace.metadata.soldr.lint]\nsteps = [\"python\"]\n",
    )
    .expect("nested manifest");
    let output = lint(&["--manifest-path", "Cargo.toml"]);
    assert_eq!(output.status.code(), Some(27), "{output:?}");
}

#[test]
fn declared_lint_extra_reports_quiet_exit_signal_and_stderr_tail() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    for (script, expected, code) in [
        ("exit 7", "exit code 7", 7),
        ("kill -TERM $$", "signal: 15", 1),
        (
            "echo fixture-detail >&2; exit 2",
            "stderr tail:\nfixture-detail",
            2,
        ),
    ] {
        let output = run_lint_extra_fixture("sh", &["-c", script], None, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert!(stderr.contains("step `sh -c"), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
    }
    let output = run_lint_extra_fixture("sh", &["-c", "echo ok"], None, false);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"ok\n");
}

#[test]
fn silent_uvx_lint_retries_with_fresh_cache_in_both_modes() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let fixture = kernal_api::fs::TemporaryDirectory::new().expect("tool fixture");
    let broken = fixture.path().join("shared");
    fs::create_dir_all(&broken).expect("shared cache");
    fs::write(broken.join("broken"), "").expect("broken cache marker");
    let tool = fixture.path().join("uvx");
    write_fake_script(
        &tool,
        "#!/bin/sh\n[ ! -e \"$UV_CACHE_DIR/broken\" ] || exit 1\n[ -d \"$UV_CACHE_DIR\" ] || exit 8\n",
    );
    for porcelain in [false, true] {
        let output = run_lint_extra_fixture(
            tool.to_str().expect("tool path"),
            &["ruff==0.12.10", "check", "."],
            Some(&broken),
            porcelain,
        );
        assert!(output.status.success(), "{output:?}");
        let evidence = if porcelain {
            let summary: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("porcelain JSON");
            fs::read_to_string(summary["log_path"].as_str().expect("log path")).expect("lint log")
        } else {
            String::from_utf8_lossy(&output.stderr).into_owned()
        };
        assert!(
            evidence.contains("retrying once with a fresh uv cache"),
            "{evidence}"
        );
        assert!(broken.join("broken").exists());
    }
}

fn run_lint_extra_fixture(
    tool: &str,
    args: &[&str],
    cache: Option<&Path>,
    porcelain: bool,
) -> std::process::Output {
    use soldr_cli::core::EnvKey;

    let root = unique_temp_dir("lint-external-diagnostic");
    fs::create_dir_all(root.join("src")).expect("workspace source dir");
    let extra = [tool]
        .into_iter()
        .chain(args.iter().copied())
        .map(|arg| toml::Value::String(arg.to_string()))
        .collect();
    let extra = toml::Value::Array(extra);
    pin_lint_toolchain(&root);
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"lint_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\n[workspace.metadata.soldr.lint]\nsteps = [\"fmt\"]\nextra = [{extra}]\n"
        ),
    )
    .expect("manifest");
    fs::write(root.join("src/lib.rs"), "").expect("source");
    let fake_cargo = install_logging_fake_cargo(&root.join("cargo.log"));
    let mut lint = isolated_soldr_command();
    lint.args(["--no-cache", "lint", "rust", "--check"])
        .current_dir(&root)
        .env_key(EnvKey::SoldrCacheDir, root.join("cache"))
        .env_key(EnvKey::SoldrTestCargoBin, fake_cargo)
        .env_key(EnvKey::SoldrPorcelain, if porcelain { "1" } else { "0" });
    if let Some(cache) = cache {
        lint.env_key(EnvKey::UvCacheDir, cache);
    }
    lint.output().expect("run external lint")
}

fn pin_lint_toolchain(root: &Path) {
    let nightly = soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    fs::write(
        root.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel='{nightly}'\n"),
    )
    .unwrap();
}
