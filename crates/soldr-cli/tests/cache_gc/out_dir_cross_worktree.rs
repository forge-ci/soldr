//! Registry crates whose build script feeds `include!(concat!(env!("OUT_DIR"), ..))`
//! must be shared across worktrees (zccache#1955).
//!
//! rustc records `OUT_DIR` as an env dependency with its absolute value, and
//! that value names the worktree's own `target/`. zccache used to fold it into
//! the artifact key verbatim, so every fresh worktree recompiled every such
//! crate -- serde, serde_core, thiserror, prost-generated protocols -- while
//! `ZCCACHE_PATH_REMAP=auto` shared everything else. Only a hand-written
//! allow-list of exact crate versions escaped, and it went stale on the next
//! patch release.
//!
//! The fixture is the smallest shape that reproduces it: two git worktrees,
//! each with its own in-tree `target/`, depending on one vendored registry
//! crate that `include!`s a build-script file. A second vendored crate that
//! embeds `env!("OUT_DIR")` as a string is the correctness control: its output
//! really does differ per worktree, so it must keep missing.

use crate::agent_worktree_share::{git, FixtureGuard};
use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use crate::common::unique_temp_dir;
use std::fs;
use std::path::Path;

const CHECKSUM: &str =
    r#"{"files":{},"package":"0000000000000000000000000000000000000000000000000000000000000000"}"#;

/// Two git worktrees of one app over the vendored registry crates, sharing
/// one cache and one isolated home.
struct Worktrees {
    _broker: common::BrokerHomeGuard,
    guard: FixtureGuard,
    workdir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    home: std::path::PathBuf,
    first: std::path::PathBuf,
    second: std::path::PathBuf,
}

impl Worktrees {
    fn new(label: &str) -> Self {
        let workdir = unique_temp_dir(label);
        let cache_dir = workdir.join("shared-cache");
        // soldr#3823: an isolated home, so the builds use this fixture's own
        // broker. On a CI runner the default home already holds a broker from
        // an earlier step (a different Soldr image); routed through it, the
        // compile journal this test tails for HIT/MISS lines is never written.
        let home = workdir.join("home");
        fs::create_dir_all(&home).expect("create isolated home");
        let broker = common::BrokerHomeGuard::new(&cache_dir, &home);
        let guard = FixtureGuard::new(workdir.clone(), cache_dir.clone()).with_home(home.clone());
        let vendor = workdir.join("vendor");
        write_vendored_crates(&vendor);
        let repo = workdir.join("repo");
        write_app(&repo, &vendor);
        let (first, second) = add_worktrees(&repo, &workdir);
        Self {
            _broker: broker,
            guard,
            workdir,
            cache_dir,
            home,
            first,
            second,
        }
    }

    fn check(&self, worktree: &Path, target_dir: Option<&Path>) -> String {
        soldr_cargo_check(worktree, &self.cache_dir, &self.home, target_dir)
    }
}

#[test]
fn include_only_out_dir_crate_hits_in_a_fresh_worktree() {
    let fixture = Worktrees::new("out-dir-cross-worktree");
    let (first, second) = (&fixture.first, &fixture.second);

    let cold = fixture.check(first, None);
    assert_eq!(
        crate_outcome(&cold, "gen_dep"),
        Some(Outcome::Miss),
        "{cold}"
    );

    // The fresh worktree differs from the first only in where it lives.
    let warm = fixture.check(second, None);
    assert_eq!(
        crate_outcome(&warm, "gen_dep"),
        Some(Outcome::Hit),
        "an include-only OUT_DIR crate must be shared across worktrees: {warm}"
    );
    assert_eq!(
        crate_outcome(&warm, "embed_dep"),
        Some(Outcome::Miss),
        "a crate that embeds its OUT_DIR path must never be served across worktrees: {warm}"
    );

    // A hit must hand Cargo dep-info for *this* worktree's OUT_DIR; otherwise
    // Cargo sees a changed env dependency and recompiles on every build.
    let rerun = fixture.check(second, None);
    assert_eq!(
        crate_outcome(&rerun, "gen_dep"),
        None,
        "cargo must consider the replayed crate fresh: {rerun}"
    );
    fixture.guard.stop_and_assert_exited();
}

/// zccache#2359: the same sharing when each worktree's `CARGO_TARGET_DIR`
/// lies outside it (Docker volumes, bosn, `ci/perf_local.py`). The root remap
/// does not cover such an `OUT_DIR`, so the generated file's absolute path
/// stayed in the `.rmeta`; the crate and every dependent (`gen_user`) missed.
#[test]
fn include_only_out_dir_crate_hits_with_external_target_dirs() {
    let fixture = Worktrees::new("out-dir-external-target");
    let target_first = fixture.workdir.join("target-first");
    let target_second = fixture.workdir.join("target-second");

    let cold = fixture.check(&fixture.first, Some(&target_first));
    assert_eq!(
        crate_outcome(&cold, "gen_dep"),
        Some(Outcome::Miss),
        "{cold}"
    );
    let warm = fixture.check(&fixture.second, Some(&target_second));
    for crate_name in ["gen_dep", "gen_user"] {
        assert_eq!(
            crate_outcome(&warm, crate_name),
            Some(Outcome::Hit),
            "{crate_name} must be shared across worktrees with external target dirs: {warm}"
        );
    }
    assert_eq!(
        crate_outcome(&warm, "embed_dep"),
        Some(Outcome::Miss),
        "a crate that embeds its OUT_DIR path must never be served across worktrees: {warm}"
    );
    let rerun = fixture.check(&fixture.second, Some(&target_second));
    assert_eq!(
        crate_outcome(&rerun, "gen_dep"),
        None,
        "cargo must consider the replayed crate fresh: {rerun}"
    );
    fixture.guard.stop_and_assert_exited();
}

fn add_worktrees(repo: &Path, workdir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    git(&["init", "-q"], repo);
    git(&["add", "."], repo);
    git(
        &[
            "-c",
            "user.email=test@soldr.invalid",
            "-c",
            "user.name=test",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
        repo,
    );
    let first = workdir.join("wt-first");
    let second = workdir.join("wt-second");
    for worktree in [&first, &second] {
        git(
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().expect("utf-8 worktree path"),
                "HEAD",
            ],
            repo,
        );
    }
    (first, second)
}

fn write_vendored_crates(vendor: &Path) {
    write_vendored(
        vendor,
        "gen-dep",
        r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));
pub fn value() -> u32 {
    GENERATED
}
"#,
    );
    write_vendored(
        vendor,
        "embed-dep",
        r#"pub const OUT_DIR: &str = env!("OUT_DIR");
"#,
    );
    // A dependent of the include-only crate: it misses whenever gen-dep's
    // rlib differs between worktrees. Needs no build script of its own.
    write_vendored_with(
        vendor,
        "gen-user",
        "pub fn doubled() -> u32 {\n    gen_dep::value() * 2\n}\n",
        "\n[dependencies]\ngen-dep = \"0.1.0\"\n",
        false,
    );
}

fn write_vendored(vendor: &Path, name: &str, lib: &str) {
    write_vendored_with(vendor, name, lib, "", true);
}

fn write_vendored_with(
    vendor: &Path,
    name: &str,
    lib: &str,
    dependencies: &str,
    with_build_script: bool,
) {
    let dir = vendor.join(name);
    fs::create_dir_all(dir.join("src")).expect("create vendored src");
    let build_field = if with_build_script {
        "build = \"build.rs\"\n"
    } else {
        ""
    };
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{build_field}{dependencies}"
        ),
    )
    .expect("write vendored manifest");
    if with_build_script {
        fs::write(
            dir.join("build.rs"),
            r#"fn main() {
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    std::fs::write(
        std::path::Path::new(&out).join("generated.rs"),
        "pub const GENERATED: u32 = 7;\n",
    )
    .expect("write generated.rs");
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
        )
        .expect("write vendored build.rs");
    }
    fs::write(dir.join("src").join("lib.rs"), lib).expect("write vendored lib.rs");
    fs::write(dir.join(".cargo-checksum.json"), CHECKSUM).expect("write checksum");
}

/// The app resolves both crates through a crates-io source replacement, so
/// Cargo treats them exactly like registry packages: `cwd` is the vendored
/// package and `-C metadata` is identical in every worktree.
fn write_app(repo: &Path, vendor: &Path) {
    fs::create_dir_all(repo.join("src")).expect("create app src");
    fs::create_dir_all(repo.join(".cargo")).expect("create .cargo");
    fs::write(
        repo.join("Cargo.toml"),
        r#"[package]
name = "out_dir_app"
version = "0.1.0"
edition = "2021"

[profile.dev]
debug = false
incremental = false

[profile.dev.build-override]
debug = false
incremental = false

[dependencies]
gen-dep = "0.1.0"
gen-user = "0.1.0"
embed-dep = "0.1.0"
"#,
    )
    .expect("write app manifest");
    fs::write(
        repo.join("src").join("main.rs"),
        "fn main() {\n    println!(\"{} {} {}\", gen_dep::value(), gen_user::doubled(), embed_dep::OUT_DIR);\n}\n",
    )
    .expect("write app main.rs");
    fs::write(
        repo.join(".cargo").join("config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"fixture\"\n\n[source.fixture]\ndirectory = \"{}\"\n",
            common::toml_string(vendor)
        ),
    )
    .expect("write cargo config");
}

/// Runs `soldr cargo check` and returns soldr's combined output. The target
/// dir stays inside the worktree unless `target_dir` names one outside it.
pub(crate) fn soldr_cargo_check(
    worktree: &Path,
    cache_dir: &Path,
    home: &Path,
    target_dir: Option<&Path>,
) -> String {
    let mut command = common::isolated_soldr_command();
    command
        .args(["cargo", "check", "--offline"])
        .current_dir(worktree)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_dir)
        // Anchor toolchain_store under the fixture root so daemon maintenance
        // never scans or hardlinks host RUSTUP_HOME (soldr#4663).
        .env_key(
            soldr_cli::core::EnvKey::SoldrToolchainStore,
            cache_dir.join("toolchain-store"),
        )
        .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
        .env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        // Keep the caller's toolchain; the isolated home has no rustup state.
        .env_key(soldr_cli::core::EnvKey::RustupHome, caller_rustup_home())
        .env_key(soldr_cli::core::EnvKey::CargoHome, home.join("cargo"))
        .env_key(soldr_cli::core::EnvKey::SoldrAllowUnpinned, "1")
        .env_remove_key(soldr_cli::core::EnvKey::CargoTargetDir);
    if let Some(target_dir) = target_dir {
        command.arg("--target-dir").arg(target_dir);
    }
    let started = std::time::Instant::now();
    let output = command.output().expect("spawn soldr cargo check");
    eprintln!(
        "out_dir_cross_worktree: soldr cargo check in {} took {:.1}s",
        worktree.display(),
        started.elapsed().as_secs_f64()
    );
    let rendered = format!(
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        output.status.success(),
        "soldr cargo check failed in {}: {rendered}",
        worktree.display(),
    );
    rendered
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Hit,
    Miss,
}

/// The outcome soldr reported for `crate_name`'s library compile, from its
/// `soldr[cache] <crate> [HIT!]` / `[MISS]` lines; `None` when it never ran.
fn crate_outcome(output: &str, crate_name: &str) -> Option<Outcome> {
    let tag = format!("soldr[cache] {crate_name} [");
    // soldr colours the `[HIT]`/`[MISS]` tag when it decides colour is on (it
    // does on GitHub Actions): `gen_dep \x1b[33m[MISS]`. Match on the text.
    let output = strip_ansi(output);
    output.lines().find_map(|line| {
        let rest = &line[line.find(&tag)? + tag.len()..];
        if rest.starts_with("HIT") {
            Some(Outcome::Hit)
        } else if rest.starts_with("MISS") {
            Some(Outcome::Miss)
        } else {
            None
        }
    })
}

/// Drop CSI escape sequences (`ESC [ ... <final byte>`), e.g. SGR colour codes.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The rustup home the test process itself uses, so a soldr child with an
/// isolated `HOME` still finds the pinned toolchain.
fn caller_rustup_home() -> std::path::PathBuf {
    if let Some(value) = soldr_cli::core::EnvKey::RustupHome
        .get_os()
        .filter(|value| !value.is_empty())
    {
        return std::path::PathBuf::from(value);
    }
    let real_home = soldr_cli::core::EnvKey::Home
        .get_os()
        .or_else(|| soldr_cli::core::EnvKey::Userprofile.get_os())
        .expect("test process has a home directory");
    std::path::PathBuf::from(real_home).join(".rustup")
}

#[test]
fn crate_outcome_reads_colorized_and_plain_tags() {
    let colored = "0.61 soldr[cache] gen_dep \u{1b}[33m[MISS]\u{1b}[0m";
    assert_eq!(crate_outcome(colored, "gen_dep"), Some(Outcome::Miss));
    let hit = "soldr[cache] gen_dep \u{1b}[32m[HIT!]\u{1b}[0m";
    assert_eq!(crate_outcome(hit, "gen_dep"), Some(Outcome::Hit));
    assert_eq!(
        crate_outcome("soldr[cache] gen_dep [MISS]", "gen_dep"),
        Some(Outcome::Miss)
    );
    assert_eq!(crate_outcome(colored, "embed_dep"), None);
}

#[test]
fn two_repos_share_registry_artifacts() {
    if soldr_platform::host::facts::os() != soldr_platform::host::facts::HostOs::Linux {
        return;
    }
    let fixture = RegistryHomeFixture::new();
    fixture.seed_registry();
    let cold = fixture.build("app_a", false, Some(&fixture.registry));
    assert_eq!(crate_outcome(&cold, "dep"), Some(Outcome::Miss), "{cold}");
    let warm = fixture.build("app_b", true, Some(&fixture.registry));
    assert_eq!(crate_outcome(&warm, "dep"), Some(Outcome::Hit), "{warm}");
    assert!(fixture.home.join(".cargo/registry/src").is_dir());
    assert!(!fixture.state.join("cargo/registry/src").exists());
    fixture.guard.stop_and_assert_exited();
}

#[test]
fn daemon_and_cli_agree() {
    if soldr_platform::host::facts::os() != soldr_platform::host::facts::HostOs::Linux {
        return;
    }
    let fixture = RegistryHomeFixture::new();
    let output = fixture.build("env_probe", true, None);
    assert_eq!(
        crate_outcome(&output, "env_probe"),
        Some(Outcome::Miss),
        "{output}"
    );
    let exe = fixture.home.join("env_probe/target/debug/env_probe");
    let result = soldr_platform::wait::output_for(
        &mut std::process::Command::new(exe),
        std::time::Duration::from_secs(10),
    )
    .expect("run compiler environment probe");
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8(result.stdout)
            .expect("Cargo home UTF-8")
            .trim(),
        fixture
            .home
            .join(".cargo")
            .to_str()
            .expect("fixture path UTF-8"),
    );
    fixture.guard.stop_and_assert_exited();
}

struct RegistryHomeFixture {
    _broker: common::BrokerHomeGuard,
    guard: FixtureGuard,
    home: std::path::PathBuf,
    state: std::path::PathBuf,
    registry: std::path::PathBuf,
    host_path: std::path::PathBuf,
    managed_path: std::path::PathBuf,
    rustup_log: std::path::PathBuf,
    rustc: std::path::PathBuf,
}

impl RegistryHomeFixture {
    fn new() -> Self {
        let root = unique_temp_dir("shared-registry-home");
        let home = root.join("home");
        let state = home.join(".soldr");
        fs::create_dir_all(state.join("cargo")).expect("managed Cargo home");
        let broker = common::BrokerHomeGuard::new(&state, &home);
        let guard = FixtureGuard::new(root, state.clone()).with_home(home.clone());

        let real_cargo = common::rustup_which("cargo");
        let rustc = std::path::PathBuf::from(common::rustup_which("rustc"));
        let host_path = home.join("host-path");
        let managed_path = home.join("managed-path");
        let rustup_log = home.join("rustup.log");
        for (path, rustup_home) in [
            (&host_path, home.join(".rustup")),
            (&managed_path, state.join("rustup")),
        ] {
            let toolchain_bin = rustup_home.join("toolchains/fixture/bin");
            fs::create_dir_all(&toolchain_bin).expect("fixture toolchain bin");
            let cargo = toolchain_bin.join("cargo");
            if fs::hard_link(&real_cargo, &cargo).is_err() {
                fs::copy(&real_cargo, &cargo).expect("copy fixture cargo");
            }
            fs::create_dir_all(path).expect("fixture PATH directory");
            common::write_fake_script(
                &path.join("rustup"),
                &common::fake_rustup_script(&rustup_log, &toolchain_bin),
            );
        }

        let registry = home.join("registry");
        Self {
            _broker: broker,
            guard,
            home,
            state,
            registry,
            host_path,
            managed_path,
            rustup_log,
            rustc,
        }
    }

    fn seed_registry(&self) {
        let dep = self.home.join("dep-1.0.0");
        fs::create_dir_all(dep.join("src")).expect("dependency sources");
        fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        )
        .expect("dependency manifest");
        fs::write(dep.join("src/lib.rs"), "pub fn value() -> u8 { 7 }\n").expect("dependency code");

        let index = self.registry.join("index/3/d");
        fs::create_dir_all(&index).expect("local registry index");
        let archive = self.registry.join("dep-1.0.0.crate");
        let packaged = soldr_platform::wait::output_for(
            std::process::Command::new("tar")
                .current_dir(&self.home)
                .args(["-czf"])
                .arg(&archive)
                .arg("dep-1.0.0"),
            std::time::Duration::from_secs(10),
        )
        .expect("package local registry dependency");
        assert!(packaged.status.success(), "{:?}", packaged.stderr);
        let checksum =
            kernal_api::hash::Sha256Hasher::digest(fs::read(archive).expect("read crate"));
        let row = serde_json::json!({
            "name": "dep", "vers": "1.0.0", "deps": [],
            "cksum": format!("{checksum:x}"), "features": {}, "yanked": false
        });
        fs::write(index.join("dep"), format!("{row}\n")).expect("write local registry index");
        // Seed both possible homes so the unpatched launcher also builds
        // offline. Give neither home a bin dir to keep Rustup selection
        // independent of the Cargo-home test.
        for cargo_home in [self.home.join(".cargo"), self.state.join("cargo")] {
            fs::create_dir_all(&cargo_home).expect("fixture Cargo home");
            fs::write(
                cargo_home.join("config.toml"),
                format!(
                    "[source.crates-io]\nreplace-with = \"fixture\"\n\
                     [source.fixture]\nlocal-registry = \"{}\"\n",
                    common::toml_string(&self.registry),
                ),
            )
            .expect("local registry config");
        }
    }

    fn build(&self, name: &str, managed: bool, registry: Option<&Path>) -> String {
        let app = self.home.join(name);
        fs::create_dir_all(app.join("src")).expect("application sources");
        fs::write(
            app.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [profile.dev]\ndebug = false\nincremental = false\n{}",
                if registry.is_some() {
                    "\n[dependencies]\ndep = \"1.0.0\"\n"
                } else {
                    ""
                }
            ),
        )
        .expect("application manifest");
        let source = if registry.is_some() {
            "fn main() { assert_eq!(dep::value(), 7); }"
        } else {
            "fn main() { println!(\"{}\", env!(\"CARGO_HOME\")); }"
        };
        fs::write(app.join("src/main.rs"), source).expect("application code");
        let (first, second) = if managed {
            (&self.managed_path, &self.host_path)
        } else {
            (&self.host_path, &self.managed_path)
        };
        let path = std::env::join_paths([first.clone(), second.clone()].into_iter().chain(
            std::env::split_paths(&soldr_cli::core::EnvKey::Path.get_os().expect("test PATH")),
        ))
        .expect("fixture PATH");
        let mut command = common::isolated_soldr_command();
        command
            .args(["cargo", "build", "--offline"])
            .current_dir(&app)
            .env_key(soldr_cli::core::EnvKey::Path, path)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &self.state)
            .env_key(
                soldr_cli::core::EnvKey::SoldrToolchainStore,
                self.state.join("toolchain-store"),
            )
            .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
            .env_key(soldr_cli::core::EnvKey::Home, &self.home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
            .env_key(soldr_cli::core::EnvKey::SoldrAllowUnpinned, "1")
            .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
            .env_key(soldr_cli::core::EnvKey::CargoTargetDir, app.join("target"))
            .env_key(soldr_cli::core::EnvKey::CargoNetOffline, "true")
            .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrRealCargo)
            .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &self.rustc)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestCargoBin)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustcBin)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustupBin);
        fs::write(&self.rustup_log, "").expect("reset rustup log");
        let output =
            soldr_platform::wait::output_for(&mut command, std::time::Duration::from_secs(60))
                .expect("run soldr build");
        let rendered = format!(
            "stdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(output.status.success(), "build {name} failed: {rendered}");
        assert!(
            fs::read_to_string(&self.rustup_log)
                .expect("rustup log")
                .contains("which cargo"),
            "fixture should resolve Cargo through rustup: {rendered}",
        );
        rendered
    }
}
